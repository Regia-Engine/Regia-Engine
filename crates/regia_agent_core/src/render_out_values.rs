// SPDX-License-Identifier: MPL-2.0
//! The values `render.out_start` accepts for its structured params: AOVs, sample formats, timelines,
//! eases and their limits. The parsers in `render_out` and the schema both read them here.

/// One AOV a job can write.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Aov {
    /// Linear view depth, meters.
    Depth,
    /// Instance and class ids.
    Id,
    /// Backward motion vectors, pixels.
    Motion,
    /// Unit surface normal, world space (ADR-3256).
    Normal,
    /// Unit surface normal, view space (camera looking down `-z`, `+x` right, `+y` up).
    NormalView,
    /// Perceptual roughness of the material at the pixel.
    Roughness,
    /// Metalness of the material at the pixel.
    Metalness,
    /// Linear base color (albedo) before lighting.
    BaseColor,
    /// Material id, stable for the whole job.
    MaterialId,
}

impl Aov {
    /// Every AOV, in the order the protocol lists them.
    pub const ALL: [Self; 9] = [
        Self::Depth,
        Self::Id,
        Self::Motion,
        Self::Normal,
        Self::NormalView,
        Self::Roughness,
        Self::Metalness,
        Self::BaseColor,
        Self::MaterialId,
    ];

    /// True for the AOVs the material pass draws (ADR-3256).
    pub fn is_material(self) -> bool {
        !matches!(self, Self::Depth | Self::Id | Self::Motion)
    }

    /// True when `png` and `png16` can hold this AOV (a 0..1 or unit-vector quantity).
    pub fn png_capable(self) -> bool {
        matches!(
            self,
            Self::Normal | Self::NormalView | Self::Roughness | Self::Metalness | Self::BaseColor
        )
    }

    /// Parses an `aovs` entry.
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "depth" => Some(Self::Depth),
            "id" => Some(Self::Id),
            "motion" => Some(Self::Motion),
            "normal" => Some(Self::Normal),
            "normal_view" => Some(Self::NormalView),
            "roughness" => Some(Self::Roughness),
            "metalness" => Some(Self::Metalness),
            "base_color" => Some(Self::BaseColor),
            "material_id" => Some(Self::MaterialId),
            _ => None,
        }
    }

    /// Stable name (protocol, manifest, file names).
    pub fn name(self) -> &'static str {
        match self {
            Self::Depth => "depth",
            Self::Id => "id",
            Self::Motion => "motion",
            Self::Normal => "normal",
            Self::NormalView => "normal_view",
            Self::Roughness => "roughness",
            Self::Metalness => "metalness",
            Self::BaseColor => "base_color",
            Self::MaterialId => "material_id",
        }
    }

    /// The channel names of this AOV's EXR file (and the channel order of its raw file).
    pub fn channels(self) -> &'static [&'static str] {
        match self {
            Self::Depth => &["Z"],
            Self::Id => &["id.instance", "id.class"],
            Self::Motion => &["motion.u", "motion.v"],
            Self::Normal => &["normal.x", "normal.y", "normal.z"],
            Self::NormalView => &["normal_view.x", "normal_view.y", "normal_view.z"],
            Self::Roughness => &["roughness"],
            Self::Metalness => &["metalness"],
            Self::BaseColor => &["base_color.r", "base_color.g", "base_color.b"],
            Self::MaterialId => &["material_id"],
        }
    }

    /// Bytes per pixel of the raw file.
    pub fn raw_bytes_per_pixel(self) -> u64 {
        4 * self.channels().len() as u64
    }
}

/// The default mixdown sample rate, Hz.
pub const DEFAULT_SAMPLE_RATE: u32 = 48_000;

/// How each sample is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleFormat {
    /// 16-bit signed integer PCM.
    Pcm16,
    /// 24-bit signed integer PCM (the default).
    Pcm24,
    /// 32-bit IEEE float (the mixer's own samples, unquantized).
    Float32,
}

impl SampleFormat {
    /// Every sample format, in the order the protocol lists them.
    pub const ALL: [Self; 3] = [Self::Pcm16, Self::Pcm24, Self::Float32];

    /// Parses the `audio.format` parameter.
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "pcm16" => Some(Self::Pcm16),
            "pcm24" => Some(Self::Pcm24),
            "float32" => Some(Self::Float32),
            _ => None,
        }
    }

    /// Stable name (protocol, manifest).
    pub fn name(self) -> &'static str {
        match self {
            Self::Pcm16 => "pcm16",
            Self::Pcm24 => "pcm24",
            Self::Float32 => "float32",
        }
    }

    /// Bits per sample.
    pub fn bits(self) -> u16 {
        match self {
            Self::Pcm16 => 16,
            Self::Pcm24 => 24,
            Self::Float32 => 32,
        }
    }

    /// Bytes per sample.
    #[doc(hidden)]
    pub fn bytes(self) -> u64 {
        u64::from(self.bits() / 8)
    }

    /// The WAV format tag: 1 = integer PCM, 3 = IEEE float.
    #[doc(hidden)]
    pub fn tag(self) -> u16 {
        if self == Self::Float32 { 3 } else { 1 }
    }

    /// Bytes before the data: RIFF, `fmt ` (18 bytes for float, with `cbSize`), a `fact` chunk for
    /// float, and the data chunk header.
    #[doc(hidden)]
    pub fn header_len(self) -> u64 {
        if self == Self::Float32 { 58 } else { 44 }
    }

    /// Appends `sample` (clamped to ±1, NaN as 0) in this format, little-endian.
    #[doc(hidden)]
    pub fn push(self, sample: f32, out: &mut Vec<u8>) {
        let x = if sample.is_nan() {
            0.0
        } else {
            sample.clamp(-1.0, 1.0)
        };
        match self {
            Self::Pcm16 => out.extend_from_slice(&((x * 32_767.0).round() as i16).to_le_bytes()),
            Self::Pcm24 => {
                let code = (x * 8_388_607.0).round() as i32;
                out.extend_from_slice(&code.to_le_bytes()[..3]);
            }
            Self::Float32 => out.extend_from_slice(&x.to_le_bytes()),
        }
    }
}

/// Which clock the WAV's samples follow (ADR-1554).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Timeline {
    /// The render clock's (the default): the mixer steps by the output frame step, so a time map
    /// changes neither the WAV's length nor its pitch.
    Render,
    /// The simulation clock's, resampled to the video's length: a time map is varispeed.
    Output,
    /// The simulation clock's, unresampled: a time map changes the WAV's length, not its pitch.
    Sim,
}

impl Timeline {
    /// Every timeline, in the order the protocol lists them.
    pub const ALL: [Self; 3] = [Self::Render, Self::Output, Self::Sim];

    /// Parses the `audio.timeline` parameter.
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "render" => Some(Self::Render),
            "output" => Some(Self::Output),
            "sim" => Some(Self::Sim),
            _ => None,
        }
    }

    /// Stable name (protocol, manifest).
    pub fn name(self) -> &'static str {
        match self {
            Self::Render => "render",
            Self::Output => "output",
            Self::Sim => "sim",
        }
    }

    /// The clock the mixer steps by: `"render"` or `"sim"` (the manifest's `clock`).
    pub fn clock(self) -> &'static str {
        match self {
            Self::Render => "render",
            Self::Output | Self::Sim => "sim",
        }
    }

    /// True when the mixer steps by the simulation clock.
    #[doc(hidden)]
    pub fn follows_sim(self) -> bool {
        self != Self::Render
    }
}

/// Most `cuts` entries a render-out request may carry.
pub const MAX_CUTS: usize = 4096;

/// Most keys a time map may have.
pub const MAX_TIME_KEYS: usize = 4096;

/// Largest scale a key may ask for (simulation time per unit of video time).
pub const MAX_KEY_SCALE: f64 = 100.0;

/// How the scale ramps into a key from the key before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ease {
    /// Smoothstep: the scale's slope is zero at both keys (the default).
    Smooth,
    /// A straight ramp.
    Linear,
    /// The earlier key's scale up to this key's frame, then a jump.
    Hold,
}

impl Ease {
    /// Every ease, in the order the protocol lists them.
    pub const ALL: [Self; 3] = [Self::Smooth, Self::Linear, Self::Hold];

    /// Parses an `ease` value.
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "smooth" => Some(Self::Smooth),
            "linear" => Some(Self::Linear),
            "hold" => Some(Self::Hold),
            _ => None,
        }
    }

    /// Stable name (protocol, manifest).
    pub fn name(self) -> &'static str {
        match self {
            Self::Smooth => "smooth",
            Self::Linear => "linear",
            Self::Hold => "hold",
        }
    }
}
