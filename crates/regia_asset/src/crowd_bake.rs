// SPDX-License-Identifier: MPL-2.0
//! The cooked crowd bake: `.crowdbake.bin` v1 (registry `crowd-bake`, `docs/formats/crowds.md` § 5).
//!
//! One file holds what the GPU needs to draw one crowd archetype: a texture of bone matrices per clip frame, and
//! an atlas of impostor views per pose frame. The engine writes it; it is rebuilt when the version or the source
//! hash differs. This module encodes and decodes the container. It does not bake and does not upload.
//!
//! [`CrowdBake::from_bytes`] compares every length with the bytes that are left before it allocates, and it
//! accepts one encoding of a value only, so decoding and encoding again gives the same bytes.

use std::collections::BTreeSet;

use thiserror::Error;

/// The registry name of the format.
pub const CROWD_BAKE_FORMAT: &str = "crowd-bake";
/// The `.crowdbake.bin` version this build reads and writes.
pub const CROWD_BAKE_FORMAT_VERSION: u32 = 1;
/// The file suffix.
pub const CROWD_BAKE_SUFFIX: &str = ".crowdbake.bin";
/// The first four bytes of the file.
pub const CROWD_BAKE_MAGIC: [u8; 4] = *b"RCBK";

/// Most joints in a baked skeleton.
pub const MAX_BAKE_JOINTS: u16 = 256;
/// Most clips in a bake.
pub const MAX_BAKE_CLIPS: usize = 64;
/// Most rows in a clip texture.
pub const MAX_CLIP_TEX_ROWS: u32 = 4096;
/// Most layers in an impostor atlas.
pub const MAX_IMPOSTOR_LAYERS: u32 = 64;
/// Longest name, in bytes.
const MAX_NAME: usize = 64;
/// The `hips_joint` value for a skeleton without one.
const NO_JOINT: u16 = u16::MAX;

const HAS_CLIP_TEXTURE: u32 = 1;
const HAS_IMPOSTOR: u32 = 2;
const HAS_TINT_MASK: u32 = 4;

/// Why a bake was refused.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum CrowdBakeError {
    /// The first four bytes are not [`CROWD_BAKE_MAGIC`].
    #[error("crowd_bake_magic: the file does not start with RCBK")]
    Magic,
    /// The version is not [`CROWD_BAKE_FORMAT_VERSION`].
    #[error(
        "crowd_bake_version: unsupported version {found} (this build reads version {CROWD_BAKE_FORMAT_VERSION})"
    )]
    Version {
        /// The version in the file.
        found: u32,
    },
    /// A value is out of range, or a length does not match the bytes.
    #[error("crowd_bake_invalid: {path}: {message}")]
    Invalid {
        /// The refused field.
        path: String,
        /// What is wrong with it.
        message: String,
    },
}

impl CrowdBakeError {
    /// The stable lowercase error code.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Magic => "crowd_bake_magic",
            Self::Version { .. } => "crowd_bake_version",
            Self::Invalid { .. } => "crowd_bake_invalid",
        }
    }
}

fn invalid(path: impl Into<String>, message: impl Into<String>) -> CrowdBakeError {
    CrowdBakeError::Invalid {
        path: path.into(),
        message: message.into(),
    }
}

/// One archetype's bake.
#[derive(Debug, Clone, PartialEq)]
pub struct CrowdBake {
    /// BLAKE3 of the source skeleton, clips and bake settings.
    pub source_hash: [u8; 32],
    /// The archetype's name.
    pub archetype: String,
    /// Joints in the skeleton, `1..=256`.
    pub joint_count: u16,
    /// The hips, if the skeleton has them.
    pub hips_joint: Option<u16>,
    /// Height of the center of a sphere around every baked pose.
    pub bound_center_y: f32,
    /// Radius of that sphere, above 0.
    pub bound_radius: f32,
    /// The clips, `1..=64`, with unique names.
    pub clips: Vec<CrowdBakeClip>,
    /// The bone matrices of every clip frame.
    pub clip_texture: Option<CrowdBakeClipTexture>,
    /// The impostor atlas.
    pub impostor: Option<CrowdBakeImpostor>,
}

/// One baked clip. Its rows and layers follow those of the clip before it.
#[derive(Debug, Clone, PartialEq)]
pub struct CrowdBakeClip {
    /// The clip's name.
    pub name: String,
    /// Length in seconds, above 0.
    pub duration_s: f32,
    /// Measured gait speed in m/s, 0 or more.
    pub ground_speed: f32,
    /// Whether the matrices are differences from a reference pose.
    pub additive: bool,
    /// Whether the clip repeats.
    pub looping: bool,
    /// Rows in the clip texture: at least 1 with a clip texture, 0 without.
    pub clip_tex_frames: u32,
    /// Layers in the impostor atlas. A clip with 0 is drawn with the layers of clip 0.
    pub impostor_frames: u16,
}

/// The texel format of a clip texture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrowdBakeTexelFormat {
    /// Four half floats, 8 bytes.
    Rgba16Float,
    /// Four floats, 16 bytes.
    Rgba32Float,
}

impl CrowdBakeTexelFormat {
    /// Bytes per texel.
    #[must_use]
    pub const fn texel_bytes(self) -> u32 {
        match self {
            Self::Rgba16Float => 8,
            Self::Rgba32Float => 16,
        }
    }
}

/// The bone matrices: one row per clip frame, three texels (the rows of a 3x4 matrix) per joint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrowdBakeClipTexture {
    /// The texel format.
    pub format: CrowdBakeTexelFormat,
    /// The rows, without padding.
    pub data: Vec<u8>,
}

/// The block format of an impostor atlas.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrowdBakeCompression {
    /// Uncompressed, 4 bytes per texel. The tint mask has 1 byte per texel.
    Rgba8,
    /// BC7, 16 bytes per 4x4 block. The tint mask is BC4, 8 bytes per 4x4 block.
    Bc7,
    /// ASTC, 16 bytes per 6x6 block. The tint mask has 1 byte per texel.
    Astc6x6,
}

impl CrowdBakeCompression {
    const fn color_bytes(self, side: u64) -> u64 {
        match self {
            Self::Rgba8 => side * side * 4,
            Self::Bc7 => side.div_ceil(4) * side.div_ceil(4) * 16,
            Self::Astc6x6 => side.div_ceil(6) * side.div_ceil(6) * 16,
        }
    }

    const fn mask_bytes(self, side: u64) -> u64 {
        match self {
            Self::Rgba8 | Self::Astc6x6 => side * side,
            Self::Bc7 => side.div_ceil(4) * side.div_ceil(4) * 8,
        }
    }
}

/// The impostor atlas: one array layer per pose frame, each a grid of hemi-octahedral views.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrowdBakeImpostor {
    /// Views along one side of the grid, `2..=16`.
    pub grid: u8,
    /// Pixels along one side of a view: 16, 32, 64 or 128.
    pub cell: u16,
    /// Mip levels per layer, `1..=8`.
    pub mip_count: u8,
    /// The block format.
    pub compression: CrowdBakeCompression,
    /// Albedo and coverage: every mip of layer 0, then of layer 1, and so on.
    pub albedo: Vec<u8>,
    /// Normal and depth, in the same order.
    pub normal_depth: Vec<u8>,
    /// The tint mask, in the same order.
    pub tint_mask: Option<Vec<u8>>,
}

impl CrowdBakeImpostor {
    /// Bytes of a color image and of a tint mask with `layers` layers.
    fn sizes(&self, layers: u32) -> (u64, u64) {
        atlas_sizes(self.grid, self.cell, self.mip_count, self.compression, layers)
    }
}

fn atlas_sizes(grid: u8, cell: u16, mips: u8, compression: CrowdBakeCompression, layers: u32) -> (u64, u64) {
    let side = u64::from(grid) * u64::from(cell);
    let (color, mask) = (0..mips)
        .map(|mip| side >> mip)
        .fold((0, 0), |(color, mask), side| {
            (
                color + compression.color_bytes(side),
                mask + compression.mask_bytes(side),
            )
        });
    (color * u64::from(layers), mask * u64::from(layers))
}

fn clip_texture_size(joints: u16, rows: u32, format: CrowdBakeTexelFormat) -> u64 {
    u64::from(joints) * 3 * u64::from(rows) * u64::from(format.texel_bytes())
}

fn check_atlas_shape(grid: u8, cell: u16, mips: u8) -> Result<(), CrowdBakeError> {
    if !(2..=16).contains(&grid) {
        return Err(invalid("imp_grid", format!("{grid} is outside 2..=16")));
    }
    if ![16, 32, 64, 128].contains(&cell) {
        return Err(invalid("imp_cell", format!("{cell} is not 16, 32, 64 or 128")));
    }
    if !(1..=8).contains(&mips) || (u32::from(grid) * u32::from(cell)) >> (mips - 1) == 0 {
        return Err(invalid(
            "imp_mip_count",
            format!("{mips} is outside 1..=8 or has a mip without texels"),
        ));
    }
    Ok(())
}

fn check_name(path: &str, name: &str) -> Result<(), CrowdBakeError> {
    if name.is_empty() || name.len() > MAX_NAME {
        return Err(invalid(
            path,
            format!("{} bytes is outside 1..={MAX_NAME}", name.len()),
        ));
    }
    Ok(())
}

fn check_len(path: &str, found: usize, wanted: u64) -> Result<(), CrowdBakeError> {
    if u64::try_from(found) == Ok(wanted) {
        return Ok(());
    }
    Err(invalid(
        path,
        format!("{found} bytes, the header asks for {wanted}"),
    ))
}

impl CrowdBake {
    /// Rows in the clip texture.
    #[must_use]
    pub fn clip_tex_rows(&self) -> u32 {
        self.clip_tex_row_offset(self.clips.len())
    }

    /// The first row of clip `index`.
    #[must_use]
    pub fn clip_tex_row_offset(&self, index: usize) -> u32 {
        let before = self.clips.iter().take(index);
        before.fold(0, |sum, clip| sum.saturating_add(clip.clip_tex_frames))
    }

    /// Layers in the impostor atlas.
    #[must_use]
    pub fn impostor_layers(&self) -> u32 {
        self.impostor_layer_offset(self.clips.len())
    }

    /// The first impostor layer of clip `index`.
    #[must_use]
    pub fn impostor_layer_offset(&self, index: usize) -> u32 {
        let before = self.clips.iter().take(index);
        before.fold(0, |sum, clip| sum.saturating_add(u32::from(clip.impostor_frames)))
    }

    /// Checks every rule of `docs/formats/crowds.md` § 5.4 that applies to a value in memory.
    ///
    /// # Errors
    /// [`CrowdBakeError::Invalid`] with the refused field.
    pub fn validate(&self) -> Result<(), CrowdBakeError> {
        self.check_header()?;
        self.check_clips()?;
        if let Some(texture) = &self.clip_texture {
            let wanted = clip_texture_size(self.joint_count, self.clip_tex_rows(), texture.format);
            check_len("clip_tex_data", texture.data.len(), wanted)?;
        }
        if let Some(impostor) = &self.impostor {
            check_atlas_shape(impostor.grid, impostor.cell, impostor.mip_count)?;
            let (color, mask) = impostor.sizes(self.impostor_layers());
            check_len("imp_albedo_data", impostor.albedo.len(), color)?;
            check_len("imp_normal_depth_data", impostor.normal_depth.len(), color)?;
            if let Some(tint) = &impostor.tint_mask {
                check_len("imp_tint_mask_data", tint.len(), mask)?;
            }
        }
        Ok(())
    }

    fn check_header(&self) -> Result<(), CrowdBakeError> {
        check_name("archetype_name", &self.archetype)?;
        if !(1..=MAX_BAKE_JOINTS).contains(&self.joint_count) {
            return Err(invalid(
                "joint_count",
                format!("{} is outside 1..={MAX_BAKE_JOINTS}", self.joint_count),
            ));
        }
        if self.hips_joint.is_some_and(|hips| hips >= self.joint_count) {
            return Err(invalid("hips_joint", "is not a joint of the skeleton"));
        }
        if !(1..=MAX_BAKE_CLIPS).contains(&self.clips.len()) {
            return Err(invalid(
                "clip_count",
                format!("{} is outside 1..={MAX_BAKE_CLIPS}", self.clips.len()),
            ));
        }
        if !self.bound_center_y.is_finite() {
            return Err(invalid("bound_center_y", "is not a finite number"));
        }
        if !self.bound_radius.is_finite() || self.bound_radius <= 0.0 {
            return Err(invalid("bound_radius", "must be a finite number above 0"));
        }
        Ok(())
    }

    fn check_clips(&self) -> Result<(), CrowdBakeError> {
        let mut names = BTreeSet::new();
        for (index, clip) in self.clips.iter().enumerate() {
            let at = |field: &str| format!("clips[{index}].{field}");
            check_name(&at("name"), &clip.name)?;
            if !names.insert(clip.name.as_str()) {
                return Err(invalid(at("name"), format!("duplicate name {:?}", clip.name)));
            }
            if !clip.duration_s.is_finite() || clip.duration_s <= 0.0 {
                return Err(invalid(at("duration_s"), "must be a finite number above 0"));
            }
            if !clip.ground_speed.is_finite() || clip.ground_speed < 0.0 {
                return Err(invalid(at("ground_speed"), "must be a finite number, 0 or more"));
            }
            if (clip.clip_tex_frames > 0) != self.clip_texture.is_some() {
                return Err(invalid(
                    at("clip_tex_frames"),
                    "must be at least 1 with a clip texture and 0 without",
                ));
            }
            if clip.impostor_frames > 0 && self.impostor.is_none() {
                return Err(invalid(
                    at("impostor_frames"),
                    "must be 0 without an impostor atlas",
                ));
            }
        }
        if self.clip_tex_rows() > MAX_CLIP_TEX_ROWS {
            return Err(invalid(
                "clip_tex_height",
                format!("{} rows, at most {MAX_CLIP_TEX_ROWS}", self.clip_tex_rows()),
            ));
        }
        if self.impostor_layers() > MAX_IMPOSTOR_LAYERS {
            return Err(invalid(
                "imp_total_layers",
                format!("{} layers, at most {MAX_IMPOSTOR_LAYERS}", self.impostor_layers()),
            ));
        }
        let first_has_layers = self.clips.first().is_some_and(|clip| clip.impostor_frames > 0);
        if self.impostor.is_some() && !first_has_layers {
            return Err(invalid(
                "clips[0].impostor_frames",
                "must be at least 1: clips without layers use those of clip 0",
            ));
        }
        Ok(())
    }

    /// Encodes the bake.
    ///
    /// # Errors
    /// The error [`Self::validate`] reports: an invalid value is not written.
    pub fn to_bytes(&self) -> Result<Vec<u8>, CrowdBakeError> {
        self.validate()?;
        let mut out = Vec::new();
        let mut flags = 0;
        if self.clip_texture.is_some() {
            flags |= HAS_CLIP_TEXTURE;
        }
        if let Some(impostor) = &self.impostor {
            flags |= HAS_IMPOSTOR;
            if impostor.tint_mask.is_some() {
                flags |= HAS_TINT_MASK;
            }
        }
        out.extend(CROWD_BAKE_MAGIC);
        out.extend(CROWD_BAKE_FORMAT_VERSION.to_le_bytes());
        out.extend(u32::to_le_bytes(flags));
        out.extend(self.source_hash);
        put_name(&mut out, "archetype_name", &self.archetype)?;
        out.extend(self.joint_count.to_le_bytes());
        out.extend(self.hips_joint.unwrap_or(NO_JOINT).to_le_bytes());
        out.extend(small("clip_count", self.clips.len())?.to_le_bytes());
        out.extend(self.bound_center_y.to_le_bytes());
        out.extend(self.bound_radius.to_le_bytes());

        let texture = self.clip_texture.as_ref();
        out.push(match texture.map(|t| t.format) {
            None => 0,
            Some(CrowdBakeTexelFormat::Rgba16Float) => 1,
            Some(CrowdBakeTexelFormat::Rgba32Float) => 2,
        });
        let width = texture.map_or(0, |_| u32::from(self.joint_count) * 3);
        out.extend(width.to_le_bytes());
        out.extend(self.clip_tex_rows().to_le_bytes());
        let texels = texture.map_or(&[][..], |t| &t.data);
        out.extend(length("clip_tex_bytes", texels)?.to_le_bytes());

        let atlas = self.impostor.as_ref();
        out.push(atlas.map_or(0, |a| a.grid));
        out.extend(atlas.map_or(0, |a| a.cell).to_le_bytes());
        out.push(atlas.map_or(0, |a| a.mip_count));
        out.extend(small("imp_total_layers", self.impostor_layers())?.to_le_bytes());
        out.push(match atlas.map(|a| a.compression) {
            None | Some(CrowdBakeCompression::Rgba8) => 0,
            Some(CrowdBakeCompression::Bc7) => 1,
            Some(CrowdBakeCompression::Astc6x6) => 2,
        });
        let albedo = atlas.map_or(&[][..], |a| &a.albedo);
        let normal_depth = atlas.map_or(&[][..], |a| &a.normal_depth);
        let tint = atlas.and_then(|a| a.tint_mask.as_deref()).unwrap_or(&[]);
        out.extend(length("imp_albedo_bytes", albedo)?.to_le_bytes());
        out.extend(length("imp_normal_depth_bytes", normal_depth)?.to_le_bytes());
        out.extend(length("imp_tint_mask_bytes", tint)?.to_le_bytes());

        for (index, clip) in self.clips.iter().enumerate() {
            put_name(&mut out, "clips.name", &clip.name)?;
            out.extend(clip.duration_s.to_le_bytes());
            out.extend(clip.ground_speed.to_le_bytes());
            out.push(u8::from(clip.additive));
            out.push(u8::from(clip.looping));
            out.extend(self.clip_tex_row_offset(index).to_le_bytes());
            out.extend(clip.clip_tex_frames.to_le_bytes());
            let layer = small("clips.impostor_layer_offset", self.impostor_layer_offset(index))?;
            out.extend(layer.to_le_bytes());
            out.extend(clip.impostor_frames.to_le_bytes());
        }
        for blob in [texels, albedo, normal_depth, tint] {
            out.extend_from_slice(blob);
        }
        Ok(out)
    }

    /// Decodes and validates a bake.
    ///
    /// # Errors
    /// [`CrowdBakeError::Magic`], [`CrowdBakeError::Version`] or [`CrowdBakeError::Invalid`].
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, CrowdBakeError> {
        let mut reader = Reader(
            bytes
                .strip_prefix(&CROWD_BAKE_MAGIC)
                .ok_or(CrowdBakeError::Magic)?,
        );
        let found = reader.u32("version")?;
        if found != CROWD_BAKE_FORMAT_VERSION {
            return Err(CrowdBakeError::Version { found });
        }
        let flags = reader.u32("flags")?;
        if flags & !(HAS_CLIP_TEXTURE | HAS_IMPOSTOR | HAS_TINT_MASK) != 0 {
            return Err(invalid("flags", format!("reserved bits are set in {flags:#x}")));
        }
        if flags & HAS_TINT_MASK != 0 && flags & HAS_IMPOSTOR == 0 {
            return Err(invalid("flags", "a tint mask needs an impostor atlas"));
        }
        let source_hash = reader.array("source_hash")?;
        let archetype = reader.name("archetype_name")?;
        let joint_count = reader.u16("joint_count")?;
        let hips = reader.u16("hips_joint")?;
        let clip_count = usize::from(reader.u16("clip_count")?);
        let bound_center_y = reader.f32("bound_center_y")?;
        let bound_radius = reader.f32("bound_radius")?;
        let texture = TextureHeader::read(&mut reader, flags, joint_count)?;
        let atlas = AtlasHeader::read(&mut reader, flags)?;
        if !(1..=MAX_BAKE_CLIPS).contains(&clip_count) {
            return Err(invalid(
                "clip_count",
                format!("{clip_count} is outside 1..={MAX_BAKE_CLIPS}"),
            ));
        }
        let mut bake = Self {
            source_hash,
            archetype,
            joint_count,
            hips_joint: (hips != NO_JOINT).then_some(hips),
            bound_center_y,
            bound_radius,
            clips: Vec::with_capacity(clip_count),
            clip_texture: None,
            impostor: None,
        };
        for index in 0..clip_count {
            let clip = read_clip(&mut reader, &bake, index)?;
            bake.clips.push(clip);
        }
        if bake.clip_tex_rows() != texture.rows {
            return Err(invalid("clip_tex_height", "is not the sum of the clips' rows"));
        }
        if bake.impostor_layers() != u32::from(atlas.layers) {
            return Err(invalid("imp_total_layers", "is not the sum of the clips' layers"));
        }
        bake.clip_texture = texture.take(&mut reader)?;
        bake.impostor = atlas.take(&mut reader)?;
        if !reader.0.is_empty() {
            return Err(invalid("(end)", format!("{} bytes too many", reader.0.len())));
        }
        bake.validate()?;
        Ok(bake)
    }
}

/// The clip texture's header fields.
struct TextureHeader {
    format: Option<CrowdBakeTexelFormat>,
    rows: u32,
    bytes: u32,
}

impl TextureHeader {
    fn read(reader: &mut Reader<'_>, flags: u32, joints: u16) -> Result<Self, CrowdBakeError> {
        let format = match reader.u8("clip_tex_format")? {
            0 => None,
            1 => Some(CrowdBakeTexelFormat::Rgba16Float),
            2 => Some(CrowdBakeTexelFormat::Rgba32Float),
            other => return Err(invalid("clip_tex_format", format!("unknown format {other}"))),
        };
        if format.is_some() != (flags & HAS_CLIP_TEXTURE != 0) {
            return Err(invalid("clip_tex_format", "does not agree with the flags"));
        }
        let width = reader.u32("clip_tex_width")?;
        if width != format.map_or(0, |_| u32::from(joints) * 3) {
            return Err(invalid(
                "clip_tex_width",
                format!("{width} is not joint_count * 3"),
            ));
        }
        let rows = reader.u32("clip_tex_height")?;
        if rows > MAX_CLIP_TEX_ROWS {
            return Err(invalid(
                "clip_tex_height",
                format!("{rows} rows, at most {MAX_CLIP_TEX_ROWS}"),
            ));
        }
        let bytes = reader.u32("clip_tex_bytes")?;
        if u64::from(bytes) != format.map_or(0, |f| clip_texture_size(joints, rows, f)) {
            return Err(invalid("clip_tex_bytes", "does not match the texture's size"));
        }
        Ok(Self { format, rows, bytes })
    }

    fn take(&self, reader: &mut Reader<'_>) -> Result<Option<CrowdBakeClipTexture>, CrowdBakeError> {
        let data = reader.blob("clip_tex_data", self.bytes)?;
        Ok(self.format.map(|format| CrowdBakeClipTexture { format, data }))
    }
}

/// The impostor atlas's header fields.
struct AtlasHeader {
    present: bool,
    has_mask: bool,
    grid: u8,
    cell: u16,
    mips: u8,
    layers: u16,
    compression: CrowdBakeCompression,
    color_bytes: u32,
    mask_bytes: u32,
}

impl AtlasHeader {
    fn read(reader: &mut Reader<'_>, flags: u32) -> Result<Self, CrowdBakeError> {
        let grid = reader.u8("imp_grid")?;
        let cell = reader.u16("imp_cell")?;
        let mips = reader.u8("imp_mip_count")?;
        let layers = reader.u16("imp_total_layers")?;
        let compression_code = reader.u8("imp_compression")?;
        let compression = match compression_code {
            0 => CrowdBakeCompression::Rgba8,
            1 => CrowdBakeCompression::Bc7,
            2 => CrowdBakeCompression::Astc6x6,
            other => return Err(invalid("imp_compression", format!("unknown format {other}"))),
        };
        let albedo_bytes = reader.u32("imp_albedo_bytes")?;
        let normal_depth_bytes = reader.u32("imp_normal_depth_bytes")?;
        let mask_bytes = reader.u32("imp_tint_mask_bytes")?;
        let header = Self {
            present: flags & HAS_IMPOSTOR != 0,
            has_mask: flags & HAS_TINT_MASK != 0,
            grid,
            cell,
            mips,
            layers,
            compression,
            color_bytes: albedo_bytes,
            mask_bytes,
        };
        if !header.present {
            let used = u32::from(grid) | u32::from(cell) | u32::from(mips) | u32::from(layers);
            let sizes = albedo_bytes | normal_depth_bytes | mask_bytes;
            if used | u32::from(compression_code) | sizes != 0 {
                return Err(invalid("imp_grid", "impostor fields must be 0 without an atlas"));
            }
            return Ok(header);
        }
        check_atlas_shape(grid, cell, mips)?;
        if u32::from(layers) > MAX_IMPOSTOR_LAYERS {
            return Err(invalid(
                "imp_total_layers",
                format!("{layers} layers, at most {MAX_IMPOSTOR_LAYERS}"),
            ));
        }
        let (color, mask) = atlas_sizes(grid, cell, mips, compression, u32::from(layers));
        if u64::from(albedo_bytes) != color {
            return Err(invalid("imp_albedo_bytes", "does not match the atlas's size"));
        }
        if u64::from(normal_depth_bytes) != color {
            return Err(invalid(
                "imp_normal_depth_bytes",
                "does not match the atlas's size",
            ));
        }
        if u64::from(mask_bytes) != if header.has_mask { mask } else { 0 } {
            return Err(invalid("imp_tint_mask_bytes", "does not match the atlas's size"));
        }
        Ok(header)
    }

    fn take(&self, reader: &mut Reader<'_>) -> Result<Option<CrowdBakeImpostor>, CrowdBakeError> {
        if !self.present {
            return Ok(None);
        }
        let albedo = reader.blob("imp_albedo_data", self.color_bytes)?;
        let normal_depth = reader.blob("imp_normal_depth_data", self.color_bytes)?;
        let mask = reader.blob("imp_tint_mask_data", self.mask_bytes)?;
        Ok(Some(CrowdBakeImpostor {
            grid: self.grid,
            cell: self.cell,
            mip_count: self.mips,
            compression: self.compression,
            albedo,
            normal_depth,
            tint_mask: self.has_mask.then_some(mask),
        }))
    }
}

/// Reads clip `index`. Its offsets must continue the clips already in `bake`.
fn read_clip(
    reader: &mut Reader<'_>,
    bake: &CrowdBake,
    index: usize,
) -> Result<CrowdBakeClip, CrowdBakeError> {
    let at = |field: &str| format!("clips[{index}].{field}");
    let name = reader.name(&at("name"))?;
    let duration_s = reader.f32(&at("duration_s"))?;
    let ground_speed = reader.f32(&at("ground_speed"))?;
    let additive = reader.bool(&at("is_additive"))?;
    let looping = reader.bool(&at("looping"))?;
    let row = reader.u32(&at("clip_tex_row_offset"))?;
    let clip_tex_frames = reader.u32(&at("clip_tex_frames"))?;
    let layer = reader.u16(&at("impostor_layer_offset"))?;
    let impostor_frames = reader.u16(&at("impostor_frames"))?;
    if row != bake.clip_tex_rows() {
        return Err(invalid(
            at("clip_tex_row_offset"),
            "must follow the clip before it",
        ));
    }
    if u32::from(layer) != bake.impostor_layers() {
        return Err(invalid(
            at("impostor_layer_offset"),
            "must follow the clip before it",
        ));
    }
    Ok(CrowdBakeClip {
        name,
        duration_s,
        ground_speed,
        additive,
        looping,
        clip_tex_frames,
        impostor_frames,
    })
}

fn small<T: TryInto<u16>>(path: &str, value: T) -> Result<u16, CrowdBakeError> {
    value
        .try_into()
        .map_err(|_| invalid(path, "does not fit 16 bits"))
}

fn length(path: &str, blob: &[u8]) -> Result<u32, CrowdBakeError> {
    u32::try_from(blob.len()).map_err(|_| invalid(path, "does not fit 32 bits"))
}

fn put_name(out: &mut Vec<u8>, path: &str, name: &str) -> Result<(), CrowdBakeError> {
    out.extend(small(path, name.len())?.to_le_bytes());
    out.extend(name.as_bytes());
    Ok(())
}

/// The bytes that are left. Every read checks its length first.
struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn bytes(&mut self, path: &str, count: usize) -> Result<&'a [u8], CrowdBakeError> {
        let left = self.0.len();
        let (head, tail) = self
            .0
            .split_at_checked(count)
            .ok_or_else(|| invalid(path, format!("needs {count} bytes, {left} are left")))?;
        self.0 = tail;
        Ok(head)
    }

    fn array<const N: usize>(&mut self, path: &str) -> Result<[u8; N], CrowdBakeError> {
        let mut out = [0; N];
        out.copy_from_slice(self.bytes(path, N)?);
        Ok(out)
    }

    fn u8(&mut self, path: &str) -> Result<u8, CrowdBakeError> {
        self.array(path).map(u8::from_le_bytes)
    }

    fn u16(&mut self, path: &str) -> Result<u16, CrowdBakeError> {
        self.array(path).map(u16::from_le_bytes)
    }

    fn u32(&mut self, path: &str) -> Result<u32, CrowdBakeError> {
        self.array(path).map(u32::from_le_bytes)
    }

    fn f32(&mut self, path: &str) -> Result<f32, CrowdBakeError> {
        self.array(path).map(f32::from_le_bytes)
    }

    fn bool(&mut self, path: &str) -> Result<bool, CrowdBakeError> {
        match self.u8(path)? {
            0 => Ok(false),
            1 => Ok(true),
            other => Err(invalid(path, format!("{other} is not 0 or 1"))),
        }
    }

    fn name(&mut self, path: &str) -> Result<String, CrowdBakeError> {
        let len = usize::from(self.u16(path)?);
        if !(1..=MAX_NAME).contains(&len) {
            return Err(invalid(path, format!("{len} bytes is outside 1..={MAX_NAME}")));
        }
        let text = std::str::from_utf8(self.bytes(path, len)?);
        text.map(str::to_owned).map_err(|_| invalid(path, "is not UTF-8"))
    }

    fn blob(&mut self, path: &str, len: u32) -> Result<Vec<u8>, CrowdBakeError> {
        let len = usize::try_from(len).map_err(|_| invalid(path, "does not fit in memory"))?;
        self.bytes(path, len).map(<[u8]>::to_vec)
    }
}

/// Older versions a loader can read. Version 1 is the first, so there are none.
#[must_use]
pub fn crowd_bake_migration_sources() -> Vec<u32> {
    Vec::new()
}

/// The shape of the format, hashed by `cargo xtask check-formats`: the fields in file order with their types.
#[must_use]
pub const fn crowd_bake_schema_fingerprint() -> &'static str {
    "RCBK le;version:u32,flags:u32{clip_tex=1,impostor=2,tint_mask=4},source_hash:[u8;32],\
     archetype_name:str16,joint_count:u16,hips_joint:u16{none=65535},clip_count:u16,bound_center_y:f32,\
     bound_radius:f32,clip_tex_format:u8{none=0,rgba16f=1,rgba32f=2},clip_tex_width:u32,clip_tex_height:u32,\
     clip_tex_bytes:u32,imp_grid:u8,imp_cell:u16,imp_mip_count:u8,imp_total_layers:u16,\
     imp_compression:u8{rgba8=0,bc7=1,astc6x6=2},imp_albedo_bytes:u32,imp_normal_depth_bytes:u32,\
     imp_tint_mask_bytes:u32;clip:name:str16,duration_s:f32,ground_speed:f32,is_additive:u8,looping:u8,\
     clip_tex_row_offset:u32,clip_tex_frames:u32,impostor_layer_offset:u16,impostor_frames:u16;\
     clip_tex_data,imp_albedo_data,imp_normal_depth_data,imp_tint_mask_data"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clip(name: &str, rows: u32, layers: u16) -> CrowdBakeClip {
        CrowdBakeClip {
            name: name.into(),
            duration_s: 1.25,
            ground_speed: 1.4,
            additive: false,
            looping: true,
            clip_tex_frames: rows,
            impostor_frames: layers,
        }
    }

    fn sample(compression: CrowdBakeCompression, tint: bool) -> CrowdBake {
        let (color, mask) = atlas_sizes(2, 16, 3, compression, 3);
        let fill = |len: u64, salt: u8| (0..len).map(|i| (i % 251) as u8 ^ salt).collect::<Vec<u8>>();
        CrowdBake {
            source_hash: [7; 32],
            archetype: "trooper".into(),
            joint_count: 2,
            hips_joint: Some(1),
            bound_center_y: 0.9,
            bound_radius: 1.1,
            clips: vec![clip("walk", 2, 2), clip("run", 1, 0), clip("sit", 3, 1)],
            clip_texture: Some(CrowdBakeClipTexture {
                format: CrowdBakeTexelFormat::Rgba16Float,
                data: fill(2 * 3 * 6 * 8, 0),
            }),
            impostor: Some(CrowdBakeImpostor {
                grid: 2,
                cell: 16,
                mip_count: 3,
                compression,
                albedo: fill(color, 1),
                normal_depth: fill(color, 2),
                tint_mask: tint.then(|| fill(mask, 3)),
            }),
        }
    }

    fn bare() -> CrowdBake {
        CrowdBake {
            clips: vec![clip("walk", 0, 0)],
            hips_joint: None,
            clip_texture: None,
            impostor: None,
            ..sample(CrowdBakeCompression::Rgba8, false)
        }
    }

    fn path(result: Result<impl Sized, CrowdBakeError>) -> String {
        match result {
            Err(CrowdBakeError::Invalid { path, .. }) => path,
            Err(other) => other.to_string(),
            Ok(_) => "accepted".into(),
        }
    }

    #[test]
    fn every_layout_reads_back_and_writes_the_same_bytes() {
        let mut bakes = vec![bare()];
        for compression in [
            CrowdBakeCompression::Rgba8,
            CrowdBakeCompression::Bc7,
            CrowdBakeCompression::Astc6x6,
        ] {
            bakes.push(sample(compression, false));
            bakes.push(sample(compression, true));
        }
        for bake in bakes {
            let bytes = bake.to_bytes().expect("writes");
            let back = CrowdBake::from_bytes(&bytes).expect("reads");
            assert_eq!(back, bake);
            assert_eq!(back.to_bytes().expect("writes"), bytes);
        }
    }

    #[test]
    fn the_header_has_the_documented_layout() {
        let bytes = sample(CrowdBakeCompression::Bc7, true)
            .to_bytes()
            .expect("writes");
        assert_eq!(&bytes[..12], b"RCBK\x01\0\0\0\x07\0\0\0");
        assert_eq!(&bytes[12..44], &[7; 32]);
        assert_eq!(&bytes[44..53], b"\x07\0trooper");
        assert_eq!(&bytes[53..59], &[2, 0, 1, 0, 3, 0]);
        assert_eq!(&bytes[59..63], &0.9_f32.to_le_bytes());
        // Format 1, width 2 * 3, height 2 + 1 + 3, 6 * 6 * 8 bytes.
        assert_eq!(&bytes[67..80], &[1, 6, 0, 0, 0, 6, 0, 0, 0, 32, 1, 0, 0]);
        // Grid 2, cell 16, 3 mips, 3 layers, BC7.
        assert_eq!(&bytes[80..87], &[2, 16, 0, 3, 3, 0, 1]);
    }

    #[test]
    fn mip_sizes_round_up_to_whole_blocks() {
        // Sides 32, 16, 8.
        let sizes = |compression| atlas_sizes(2, 16, 3, compression, 1);
        assert_eq!(sizes(CrowdBakeCompression::Rgba8), (4 * 1344, 1344));
        assert_eq!(sizes(CrowdBakeCompression::Bc7), (16 * 84, 8 * 84));
        assert_eq!(sizes(CrowdBakeCompression::Astc6x6), (16 * (36 + 9 + 4), 1344));
    }

    #[test]
    fn every_cut_and_every_extra_byte_is_refused() {
        let bytes = sample(CrowdBakeCompression::Astc6x6, true)
            .to_bytes()
            .expect("writes");
        for len in 0..bytes.len() {
            let error = CrowdBake::from_bytes(&bytes[..len]).expect_err("cut short");
            let code = if len < 4 {
                "crowd_bake_magic"
            } else {
                "crowd_bake_invalid"
            };
            assert_eq!(error.code(), code, "{len} bytes");
        }
        let mut long = bytes;
        long.push(0);
        assert_eq!(path(CrowdBake::from_bytes(&long)), "(end)");
    }

    #[test]
    fn a_changed_byte_never_panics_and_never_reads_back_differently() {
        let bytes = sample(CrowdBakeCompression::Bc7, true)
            .to_bytes()
            .expect("writes");
        // Magic to the end of the clip directory.
        for index in 0..240 {
            for value in [0, 1, 2, 0x7f, 0x80, 0xff] {
                let mut changed = bytes.clone();
                changed[index] = value;
                if let Ok(bake) = CrowdBake::from_bytes(&changed) {
                    assert_eq!(
                        bake.to_bytes().expect("writes"),
                        changed,
                        "byte {index} = {value}"
                    );
                }
            }
        }
    }

    #[test]
    fn header_fields_are_checked() {
        let bytes = sample(CrowdBakeCompression::Rgba8, true)
            .to_bytes()
            .expect("writes");
        let with = |at: usize, value: u8| {
            let mut changed = bytes.clone();
            changed[at] = value;
            CrowdBake::from_bytes(&changed)
        };
        assert_eq!(with(0, b'X'), Err(CrowdBakeError::Magic));
        assert_eq!(with(4, 2), Err(CrowdBakeError::Version { found: 2 }));
        for (at, value, field) in [
            (8, 0x0f, "flags"),
            (8, 0x05, "flags"),
            (8, 0x06, "clip_tex_format"),
            (44, 0, "archetype_name"),
            (46, 0xff, "archetype_name"),
            (55, 2, "hips_joint"),
            (57, 0, "clip_count"),
            (57, 65, "clip_count"),
            (67, 3, "clip_tex_format"),
            (68, 5, "clip_tex_width"),
            (72, 7, "clip_tex_bytes"),
            (73, 0xff, "clip_tex_height"),
            (76, 33, "clip_tex_bytes"),
            (80, 1, "imp_grid"),
            (81, 17, "imp_cell"),
            (83, 9, "imp_mip_count"),
            (84, 65, "imp_total_layers"),
            (86, 3, "imp_compression"),
            (87, 1, "imp_albedo_bytes"),
            (91, 1, "imp_normal_depth_bytes"),
            (95, 1, "imp_tint_mask_bytes"),
        ] {
            assert_eq!(path(with(at, value)), field, "byte {at} = {value}");
        }
    }

    #[test]
    fn values_that_no_reader_accepts_are_not_written() {
        type Change = fn(&mut CrowdBake);
        let cases: [(Change, &str); 17] = [
            (|b| b.archetype.clear(), "archetype_name"),
            (|b| b.joint_count = 0, "joint_count"),
            (|b| b.joint_count = 257, "joint_count"),
            (|b| b.hips_joint = Some(2), "hips_joint"),
            (|b| b.clips.clear(), "clip_count"),
            (|b| b.bound_center_y = f32::NAN, "bound_center_y"),
            (|b| b.bound_radius = 0.0, "bound_radius"),
            (|b| b.clips[1].name = "walk".into(), "clips[1].name"),
            (|b| b.clips[1].duration_s = 0.0, "clips[1].duration_s"),
            (|b| b.clips[1].ground_speed = -1.0, "clips[1].ground_speed"),
            (|b| b.clips[1].clip_tex_frames = 0, "clips[1].clip_tex_frames"),
            (|b| b.clips[1].clip_tex_frames = 4096, "clip_tex_height"),
            (|b| b.clips[1].impostor_frames = 64, "imp_total_layers"),
            (|b| b.clips[0].impostor_frames = 0, "clips[0].impostor_frames"),
            (|b| b.clip_texture = None, "clips[0].clip_tex_frames"),
            (|b| b.impostor = None, "clips[0].impostor_frames"),
            (
                |b| {
                    if let Some(texture) = &mut b.clip_texture {
                        texture.data.pop();
                    }
                },
                "clip_tex_data",
            ),
        ];
        for (change, field) in cases {
            let mut bake = sample(CrowdBakeCompression::Rgba8, true);
            change(&mut bake);
            assert_eq!(path(bake.to_bytes()), field);
        }
    }

    #[test]
    fn a_huge_length_is_refused_before_it_is_allocated() {
        let mut bake = bare();
        bake.joint_count = 256;
        let mut bytes = bake.to_bytes().expect("writes");
        // A full-size clip texture that the file does not contain: 768 texels by 4096 rows, 16 bytes each.
        bytes[8] = 1;
        bytes[67] = 2;
        bytes[68..72].copy_from_slice(&768_u32.to_le_bytes());
        bytes[72..76].copy_from_slice(&4096_u32.to_le_bytes());
        bytes[76..80].copy_from_slice(&(768 * 4096 * 16_u32).to_le_bytes());
        let rows = bytes.len() - 8;
        bytes[rows..rows + 4].copy_from_slice(&4096_u32.to_le_bytes());
        let error = CrowdBake::from_bytes(&bytes).expect_err("the texture is missing");
        assert_eq!(
            error.to_string(),
            "crowd_bake_invalid: clip_tex_data: needs 50331648 bytes, 0 are left"
        );
    }
}
