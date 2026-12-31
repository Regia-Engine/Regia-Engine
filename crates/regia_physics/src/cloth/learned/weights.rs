// SPDX-License-Identifier: MPL-2.0
//! Learned-cloth optimizer weights: the fixed tensor table of the 113,574-parameter network and
//! the `.clothnet.bin` version 1 codec (spec 55 § 11.4, `docs/formats/garment.md`).
//!
//! The file is little-endian and 4-byte aligned: a 96-byte header, the raw weight payload (`f32`
//! or IEEE binary16), then a provenance trailer. Decoding validates the architecture fields, every
//! weight, the payload BLAKE3 stored in the header and, when a garment names the model, the
//! BLAKE3 of the whole file.

use thiserror::Error;

/// File magic of a `.clothnet.bin` weights file.
pub const CLOTHNET_MAGIC: [u8; 4] = *b"RCLN";

/// Newest `.clothnet.bin` format version this build reads and the version it writes.
pub const CLOTHNET_FORMAT_VERSION: u32 = 1;

/// Architecture identifier of the width-96, depth-1 optimizer.
pub const CLOTHNET_ARCHITECTURE_ID: u32 = 1;

/// Size in bytes of the fixed `.clothnet.bin` header.
pub const CLOTHNET_HEADER_BYTES: usize = 96;

/// Longest `notes` trailer string in bytes.
pub const CLOTHNET_MAX_NOTES_BYTES: usize = 1024;

/// Scalar input channels per vertex (three `vec3` inputs).
pub const NET_INPUT_DIM: usize = 9;

/// Hidden width of the optimizer.
pub const NET_HIDDEN_DIM: usize = 96;

/// Hidden width of the block MLP.
pub const NET_MLP_DIM: usize = 384;

/// Output channels of each head (one per axis).
pub const NET_OUTPUT_DIM: usize = 3;

/// Number of message-passing blocks.
pub const NET_DEPTH: usize = 1;

/// Exact number of float parameters of the optimizer.
pub const NET_PARAM_COUNT: usize = 113_574;

/// Number of tensors in the weight payload.
pub const TENSOR_COUNT: usize = 24;

/// License tag of weights generated in-tree from a seed; never a trained model.
pub const LICENSE_TEST_SEEDED_RANDOM: &str = "test-seeded-random";

/// License tags a `.clothnet.bin` file may carry.
pub const ALLOWED_LICENSES: [&str; 3] = ["Regia-owned", "CC0-1.0", LICENSE_TEST_SEEDED_RANDOM];

const FLAG_TRAINED_WITH_REST_DIHEDRALS: u32 = 1;

/// Shape and payload position of one weight tensor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TensorSpec {
    /// Tensor name as listed in the format document.
    pub name: &'static str,
    /// Output dimension (rows of a row-major matrix, or the length of a vector).
    pub rows: usize,
    /// Input dimension (columns of a row-major matrix, `1` for a vector).
    pub cols: usize,
    /// Index of the first element in the flat parameter array.
    pub offset: usize,
}

impl TensorSpec {
    /// Number of scalar elements.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.rows * self.cols
    }

    /// Whether the tensor holds no elements (never true for the pinned table).
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

const TENSOR_SHAPES: [(&str, usize, usize); TENSOR_COUNT] = [
    ("input_encoder.0.weight", NET_HIDDEN_DIM, NET_INPUT_DIM),
    ("input_encoder.0.bias", NET_HIDDEN_DIM, 1),
    ("input_encoder.2.weight", NET_HIDDEN_DIM, NET_HIDDEN_DIM),
    ("input_encoder.2.bias", NET_HIDDEN_DIM, 1),
    ("block.norm1.weight", NET_HIDDEN_DIM, 1),
    ("block.norm1.bias", NET_HIDDEN_DIM, 1),
    ("block.msg_proj.weight", NET_HIDDEN_DIM, NET_HIDDEN_DIM),
    ("block.msg_proj.bias", NET_HIDDEN_DIM, 1),
    ("block.norm2.weight", NET_HIDDEN_DIM, 1),
    ("block.norm2.bias", NET_HIDDEN_DIM, 1),
    ("block.mlp.0.weight", NET_MLP_DIM, NET_HIDDEN_DIM),
    ("block.mlp.0.bias", NET_MLP_DIM, 1),
    ("block.mlp.2.weight", NET_HIDDEN_DIM, NET_MLP_DIM),
    ("block.mlp.2.bias", NET_HIDDEN_DIM, 1),
    ("output_norm.weight", NET_HIDDEN_DIM, 1),
    ("output_norm.bias", NET_HIDDEN_DIM, 1),
    ("direction_head.0.weight", NET_HIDDEN_DIM, NET_HIDDEN_DIM),
    ("direction_head.0.bias", NET_HIDDEN_DIM, 1),
    ("direction_head.2.weight", NET_OUTPUT_DIM, NET_HIDDEN_DIM),
    ("direction_head.2.bias", NET_OUTPUT_DIM, 1),
    ("scale_head.0.weight", NET_HIDDEN_DIM, NET_HIDDEN_DIM),
    ("scale_head.0.bias", NET_HIDDEN_DIM, 1),
    ("scale_head.2.weight", NET_OUTPUT_DIM, NET_HIDDEN_DIM),
    ("scale_head.2.bias", NET_OUTPUT_DIM, 1),
];

const fn build_tensor_table() -> [TensorSpec; TENSOR_COUNT] {
    let mut table = [TensorSpec {
        name: "",
        rows: 0,
        cols: 0,
        offset: 0,
    }; TENSOR_COUNT];
    let mut index = 0;
    let mut offset = 0;
    while index < TENSOR_COUNT {
        let (name, rows, cols) = TENSOR_SHAPES[index];
        table[index] = TensorSpec {
            name,
            rows,
            cols,
            offset,
        };
        offset += rows * cols;
        index += 1;
    }
    table
}

/// The 24 weight tensors in payload order, each stored row-major.
pub const TENSORS: [TensorSpec; TENSOR_COUNT] = build_tensor_table();

const _: () = assert!(TENSORS[TENSOR_COUNT - 1].offset + TENSORS[TENSOR_COUNT - 1].len() == NET_PARAM_COUNT);

/// Index into [`TENSORS`]: `input_encoder.0.weight`.
pub const T_INPUT_ENCODER_0_WEIGHT: usize = 0;
/// Index into [`TENSORS`]: `input_encoder.0.bias`.
pub const T_INPUT_ENCODER_0_BIAS: usize = 1;
/// Index into [`TENSORS`]: `input_encoder.2.weight`.
pub const T_INPUT_ENCODER_2_WEIGHT: usize = 2;
/// Index into [`TENSORS`]: `input_encoder.2.bias`.
pub const T_INPUT_ENCODER_2_BIAS: usize = 3;
/// Index into [`TENSORS`]: `block.norm1.weight`.
pub const T_BLOCK_NORM1_WEIGHT: usize = 4;
/// Index into [`TENSORS`]: `block.norm1.bias`.
pub const T_BLOCK_NORM1_BIAS: usize = 5;
/// Index into [`TENSORS`]: `block.msg_proj.weight`.
pub const T_BLOCK_MSG_PROJ_WEIGHT: usize = 6;
/// Index into [`TENSORS`]: `block.msg_proj.bias`.
pub const T_BLOCK_MSG_PROJ_BIAS: usize = 7;
/// Index into [`TENSORS`]: `block.norm2.weight`.
pub const T_BLOCK_NORM2_WEIGHT: usize = 8;
/// Index into [`TENSORS`]: `block.norm2.bias`.
pub const T_BLOCK_NORM2_BIAS: usize = 9;
/// Index into [`TENSORS`]: `block.mlp.0.weight`.
pub const T_BLOCK_MLP_0_WEIGHT: usize = 10;
/// Index into [`TENSORS`]: `block.mlp.0.bias`.
pub const T_BLOCK_MLP_0_BIAS: usize = 11;
/// Index into [`TENSORS`]: `block.mlp.2.weight`.
pub const T_BLOCK_MLP_2_WEIGHT: usize = 12;
/// Index into [`TENSORS`]: `block.mlp.2.bias`.
pub const T_BLOCK_MLP_2_BIAS: usize = 13;
/// Index into [`TENSORS`]: `output_norm.weight`.
pub const T_OUTPUT_NORM_WEIGHT: usize = 14;
/// Index into [`TENSORS`]: `output_norm.bias`.
pub const T_OUTPUT_NORM_BIAS: usize = 15;
/// Index into [`TENSORS`]: `direction_head.0.weight`.
pub const T_DIRECTION_HEAD_0_WEIGHT: usize = 16;
/// Index into [`TENSORS`]: `direction_head.0.bias`.
pub const T_DIRECTION_HEAD_0_BIAS: usize = 17;
/// Index into [`TENSORS`]: `direction_head.2.weight`.
pub const T_DIRECTION_HEAD_2_WEIGHT: usize = 18;
/// Index into [`TENSORS`]: `direction_head.2.bias`.
pub const T_DIRECTION_HEAD_2_BIAS: usize = 19;
/// Index into [`TENSORS`]: `scale_head.0.weight`.
pub const T_SCALE_HEAD_0_WEIGHT: usize = 20;
/// Index into [`TENSORS`]: `scale_head.0.bias`.
pub const T_SCALE_HEAD_0_BIAS: usize = 21;
/// Index into [`TENSORS`]: `scale_head.2.weight`.
pub const T_SCALE_HEAD_2_WEIGHT: usize = 22;
/// Index into [`TENSORS`]: `scale_head.2.bias`.
pub const T_SCALE_HEAD_2_BIAS: usize = 23;

/// Storage precision of the weight payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ClothNetPrecision {
    /// 32-bit floats (`454,296` payload bytes).
    #[default]
    F32,
    /// IEEE binary16 floats (`227,148` payload bytes).
    F16,
}

impl ClothNetPrecision {
    /// Bytes per stored weight.
    #[must_use]
    pub const fn bytes_per_weight(self) -> usize {
        match self {
            Self::F32 => 4,
            Self::F16 => 2,
        }
    }

    const fn header_value(self) -> u32 {
        match self {
            Self::F32 => 0,
            Self::F16 => 1,
        }
    }
}

/// Errors returned when a `.clothnet.bin` file or a set of weights is rejected.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ClothNetError {
    /// The file is malformed, has the wrong architecture or precision, holds a non-finite weight,
    /// fails its payload hash, or carries a license tag that is not allowed.
    #[error("invalid cloth network weights: {0}")]
    Invalid(String),
    /// The file was written by a newer format version than this build reads.
    #[error("cloth network weights format version {0} is newer than supported version 1")]
    UnsupportedVersion(u32),
    /// The BLAKE3 of the whole file differs from the hash the garment asset recorded.
    #[error("cloth network weights hash mismatch: expected {expected}, file has {actual}")]
    HashMismatch {
        /// Hash recorded by the referencing garment asset (64 lowercase hex digits).
        expected: String,
        /// Hash of the file that was loaded (64 lowercase hex digits).
        actual: String,
    },
}

impl ClothNetError {
    /// Lowercase ASCII error code for agent-protocol reporting.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Invalid(_) => "clothnet_invalid",
            Self::UnsupportedVersion(_) => "clothnet_unsupported_version",
            Self::HashMismatch { .. } => "clothnet_hash_mismatch",
        }
    }
}

/// Header and trailer fields of a weights file other than the weights themselves.
#[derive(Debug, Clone, PartialEq)]
pub struct ClothNetMeta {
    /// Storage precision of the payload.
    pub precision: ClothNetPrecision,
    /// Per-axis logarithm of the step scale at the start of every substep, each in `[-20, 0]`.
    pub log_scale_init: [f32; 3],
    /// Epsilon added under the square root of the free-vertex gradient RMS.
    pub rms_eps: f32,
    /// Epsilon added to the variance of every layer normalization.
    pub layernorm_eps: f32,
    /// Whether training used per-hinge rest dihedral angles.
    pub trained_with_rest_dihedrals: bool,
    /// BLAKE3 of the training dataset manifest; all zero only for seeded-random weights.
    pub dataset_manifest_blake3: [u8; 32],
    /// Number of optimizer steps the weights were trained for.
    pub train_steps: u64,
    /// Seed of the training run or of the seeded-random generator.
    pub train_seed: u64,
    /// License tag, one of [`ALLOWED_LICENSES`].
    pub license: String,
    /// Free-form notes of at most [`CLOTHNET_MAX_NOTES_BYTES`] bytes.
    pub notes: String,
}

impl Default for ClothNetMeta {
    fn default() -> Self {
        Self {
            precision: ClothNetPrecision::F32,
            log_scale_init: super::DEFAULT_LOG_SCALE_INIT,
            rms_eps: super::DEFAULT_RMS_EPS,
            layernorm_eps: super::DEFAULT_LAYERNORM_EPS,
            trained_with_rest_dihedrals: false,
            dataset_manifest_blake3: [0; 32],
            train_steps: 0,
            train_seed: 0,
            license: LICENSE_TEST_SEEDED_RANDOM.to_owned(),
            notes: String::new(),
        }
    }
}

/// Validated weights of the learned-cloth optimizer.
#[derive(Debug, Clone, PartialEq)]
pub struct ClothNetWeights {
    meta: ClothNetMeta,
    values: Vec<f32>,
}

/// Converts an `f32` to IEEE binary16 bits, rounding to nearest with ties to even.
///
/// Magnitudes above the largest finite binary16 value become infinity.
#[must_use]
pub fn f32_to_f16_bits(value: f32) -> u16 {
    let bits = value.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exponent = ((bits >> 23) & 0xFF) as i32;
    let mantissa = bits & 0x007F_FFFF;
    if exponent == 0xFF {
        let payload = if mantissa == 0 { 0 } else { 0x0200 };
        return sign | 0x7C00 | payload;
    }
    let half_exponent = exponent - 112;
    if half_exponent >= 0x1F {
        return sign | 0x7C00;
    }
    if half_exponent <= 0 {
        if half_exponent < -10 {
            return sign;
        }
        let full = mantissa | 0x0080_0000;
        let shift = (14 - half_exponent) as u32;
        let kept = full >> shift;
        let remainder = full & ((1u32 << shift) - 1);
        let halfway = 1u32 << (shift - 1);
        let round_up = remainder > halfway || (remainder == halfway && (kept & 1) == 1);
        return sign | (kept + u32::from(round_up)) as u16;
    }
    let kept = ((half_exponent as u32) << 10) | (mantissa >> 13);
    let remainder = mantissa & 0x1FFF;
    let round_up = remainder > 0x1000 || (remainder == 0x1000 && (kept & 1) == 1);
    // A mantissa carry moves into the exponent field, which yields the next power of two or
    // infinity as required.
    sign | (kept + u32::from(round_up)) as u16
}

/// Converts IEEE binary16 bits to the `f32` with the same value.
#[must_use]
pub fn f16_bits_to_f32(bits: u16) -> f32 {
    let sign = u32::from(bits & 0x8000) << 16;
    let exponent = u32::from((bits >> 10) & 0x1F);
    let mantissa = u32::from(bits & 0x03FF);
    let out = if exponent == 0 {
        if mantissa == 0 {
            sign
        } else {
            let shift = mantissa.leading_zeros() - 21;
            let normalized = (mantissa << shift) & 0x03FF;
            sign | ((113 - shift) << 23) | (normalized << 13)
        }
    } else if exponent == 0x1F {
        sign | 0x7F80_0000 | (mantissa << 13)
    } else {
        sign | ((exponent + 112) << 23) | (mantissa << 13)
    };
    f32::from_bits(out)
}

/// Rounds an `f32` to the nearest value representable in IEEE binary16.
#[must_use]
pub fn round_to_f16(value: f32) -> f32 {
    f16_bits_to_f32(f32_to_f16_bits(value))
}

fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Uniform sample in `[-1, 1)` built from the top 24 bits of one generator output.
fn uniform_signed(state: &mut u64) -> f32 {
    let bits = (splitmix64(state) >> 40) as u32;
    bits as f32 * (2.0 / 16_777_216.0) - 1.0
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, len: usize, what: &str) -> Result<&'a [u8], ClothNetError> {
        let end = self
            .at
            .checked_add(len)
            .filter(|&end| end <= self.bytes.len())
            .ok_or_else(|| ClothNetError::Invalid(format!("file ends inside {what}")))?;
        let out = &self.bytes[self.at..end];
        self.at = end;
        Ok(out)
    }

    fn array<const N: usize>(&mut self, what: &str) -> Result<[u8; N], ClothNetError> {
        let slice = self.take(N, what)?;
        let mut out = [0u8; N];
        out.copy_from_slice(slice);
        Ok(out)
    }

    fn u32(&mut self, what: &str) -> Result<u32, ClothNetError> {
        Ok(u32::from_le_bytes(self.array(what)?))
    }

    fn u64(&mut self, what: &str) -> Result<u64, ClothNetError> {
        Ok(u64::from_le_bytes(self.array(what)?))
    }

    fn f32(&mut self, what: &str) -> Result<f32, ClothNetError> {
        Ok(f32::from_le_bytes(self.array(what)?))
    }

    /// Reads a `u32` length, that many UTF-8 bytes, and zero padding to a 4-byte boundary.
    fn string(&mut self, what: &str, max_len: usize) -> Result<String, ClothNetError> {
        let len = self.u32(what)? as usize;
        if len > max_len {
            return Err(ClothNetError::Invalid(format!(
                "{what} is {len} bytes, more than the limit of {max_len}"
            )));
        }
        let text = self.take(len, what)?;
        let padding = self.take(len.next_multiple_of(4) - len, what)?;
        if padding.iter().any(|&b| b != 0) {
            return Err(ClothNetError::Invalid(format!("{what} padding is not zero")));
        }
        std::str::from_utf8(text)
            .map(str::to_owned)
            .map_err(|_| ClothNetError::Invalid(format!("{what} is not valid UTF-8")))
    }
}

fn expect_field(what: &str, actual: u32, expected: usize) -> Result<(), ClothNetError> {
    if actual as usize == expected {
        Ok(())
    } else {
        Err(ClothNetError::Invalid(format!(
            "{what} is {actual}, this build requires {expected}"
        )))
    }
}

fn write_string(out: &mut Vec<u8>, text: &str) {
    out.extend_from_slice(&(text.len() as u32).to_le_bytes());
    out.extend_from_slice(text.as_bytes());
    out.resize(out.len().next_multiple_of(4), 0);
}

impl ClothNetWeights {
    /// Builds weights from a flat parameter array in [`TENSORS`] order.
    ///
    /// With [`ClothNetPrecision::F16`] every value is first rounded to the nearest binary16 value,
    /// so the stored weights equal what a file round trip returns.
    ///
    /// # Errors
    /// Returns [`ClothNetError::Invalid`] if the parameter count is not [`NET_PARAM_COUNT`], a
    /// value is not finite (after rounding), or a metadata field is out of range.
    pub fn new(mut values: Vec<f32>, meta: ClothNetMeta) -> Result<Self, ClothNetError> {
        if values.len() != NET_PARAM_COUNT {
            return Err(ClothNetError::Invalid(format!(
                "parameter count is {}, this build requires {NET_PARAM_COUNT}",
                values.len()
            )));
        }
        if meta.precision == ClothNetPrecision::F16 {
            for value in &mut values {
                *value = round_to_f16(*value);
            }
        }
        if let Some(index) = values.iter().position(|v| !v.is_finite()) {
            return Err(ClothNetError::Invalid(format!("weight {index} is not finite")));
        }
        if meta
            .log_scale_init
            .iter()
            .any(|v| !v.is_finite() || !(super::MIN_LOG_SCALE..=0.0).contains(v))
        {
            return Err(ClothNetError::Invalid(format!(
                "log_scale_init {:?} must be finite and inside [-20, 0]",
                meta.log_scale_init
            )));
        }
        if !meta.rms_eps.is_finite() || meta.rms_eps <= 0.0 {
            return Err(ClothNetError::Invalid(format!(
                "rms_eps {} must be finite and positive",
                meta.rms_eps
            )));
        }
        if !meta.layernorm_eps.is_finite() || meta.layernorm_eps <= 0.0 {
            return Err(ClothNetError::Invalid(format!(
                "layernorm_eps {} must be finite and positive",
                meta.layernorm_eps
            )));
        }
        if !ALLOWED_LICENSES.contains(&meta.license.as_str()) {
            return Err(ClothNetError::Invalid(format!(
                "license {:?} is not allowed",
                meta.license
            )));
        }
        if meta.dataset_manifest_blake3 == [0; 32] && meta.license != LICENSE_TEST_SEEDED_RANDOM {
            return Err(ClothNetError::Invalid(
                "a zero dataset manifest hash is only allowed for seeded-random weights".into(),
            ));
        }
        if meta.notes.len() > CLOTHNET_MAX_NOTES_BYTES {
            return Err(ClothNetError::Invalid(format!(
                "notes are {} bytes, more than the limit of {CLOTHNET_MAX_NOTES_BYTES}",
                meta.notes.len()
            )));
        }
        Ok(Self { meta, values })
    }

    /// Generates untrained weights from `seed` for tests and parity fixtures.
    ///
    /// Linear weights and biases are uniform in `±1/sqrt(fan_in)`, layer-normalization gains are
    /// `1 ± 0.1` and their biases `±0.1`. The head output layers are random rather than zero so a
    /// forward pass exercises every parameter. The result carries the
    /// [`LICENSE_TEST_SEEDED_RANDOM`] tag.
    #[must_use]
    pub fn seeded_random(seed: u64) -> Self {
        let mut state = seed;
        let mut values = Vec::with_capacity(NET_PARAM_COUNT);
        for (index, spec) in TENSORS.iter().enumerate() {
            let is_norm = matches!(
                index,
                T_BLOCK_NORM1_WEIGHT
                    | T_BLOCK_NORM1_BIAS
                    | T_BLOCK_NORM2_WEIGHT
                    | T_BLOCK_NORM2_BIAS
                    | T_OUTPUT_NORM_WEIGHT
                    | T_OUTPUT_NORM_BIAS
            );
            let is_gain = matches!(
                index,
                T_BLOCK_NORM1_WEIGHT | T_BLOCK_NORM2_WEIGHT | T_OUTPUT_NORM_WEIGHT
            );
            // A bias shares the fan-in of the weight matrix that precedes it in the table.
            let fan_in = if spec.cols > 1 {
                spec.cols
            } else {
                TENSORS[index.saturating_sub(1)].cols.max(1)
            };
            let bound = (1.0 / fan_in as f32).sqrt();
            for _ in 0..spec.len() {
                let u = uniform_signed(&mut state);
                values.push(if is_gain {
                    1.0 + 0.1 * u
                } else if is_norm {
                    0.1 * u
                } else {
                    bound * u
                });
            }
        }
        Self {
            meta: ClothNetMeta {
                train_seed: seed,
                ..ClothNetMeta::default()
            },
            values,
        }
    }

    /// Returns a copy stored at `precision`; converting to binary16 rounds every weight.
    ///
    /// # Errors
    /// Returns [`ClothNetError::Invalid`] if a weight overflows binary16.
    pub fn with_precision(&self, precision: ClothNetPrecision) -> Result<Self, ClothNetError> {
        Self::new(
            self.values.clone(),
            ClothNetMeta {
                precision,
                ..self.meta.clone()
            },
        )
    }

    /// Header and trailer fields.
    #[must_use]
    pub fn meta(&self) -> &ClothNetMeta {
        &self.meta
    }

    /// Storage precision of the weights.
    #[must_use]
    pub fn precision(&self) -> ClothNetPrecision {
        self.meta.precision
    }

    /// Number of float parameters (always [`NET_PARAM_COUNT`]).
    #[must_use]
    pub fn parameter_count(&self) -> usize {
        self.values.len()
    }

    /// All parameters in [`TENSORS`] order.
    #[must_use]
    pub fn values(&self) -> &[f32] {
        &self.values
    }

    /// Elements of the tensor at `index` in [`TENSORS`], row-major; empty if `index` is out of
    /// range.
    #[must_use]
    pub fn tensor(&self, index: usize) -> &[f32] {
        TENSORS
            .get(index)
            .and_then(|spec| self.values.get(spec.offset..spec.offset + spec.len()))
            .unwrap_or(&[])
    }

    /// Raw little-endian weight payload at the stored precision.
    #[must_use]
    pub fn payload_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.values.len() * self.meta.precision.bytes_per_weight());
        match self.meta.precision {
            ClothNetPrecision::F32 => {
                for value in &self.values {
                    out.extend_from_slice(&value.to_le_bytes());
                }
            }
            ClothNetPrecision::F16 => {
                for value in &self.values {
                    out.extend_from_slice(&f32_to_f16_bits(*value).to_le_bytes());
                }
            }
        }
        out
    }

    /// Encodes the weights as a `.clothnet.bin` version 1 file.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let payload = self.payload_bytes();
        let mut out = Vec::with_capacity(CLOTHNET_HEADER_BYTES + payload.len() + 96);
        out.extend_from_slice(&CLOTHNET_MAGIC);
        for field in [
            CLOTHNET_FORMAT_VERSION,
            CLOTHNET_ARCHITECTURE_ID,
            self.meta.precision.header_value(),
            NET_INPUT_DIM as u32,
            NET_HIDDEN_DIM as u32,
            NET_MLP_DIM as u32,
            NET_OUTPUT_DIM as u32,
            NET_DEPTH as u32,
            NET_PARAM_COUNT as u32,
        ] {
            out.extend_from_slice(&field.to_le_bytes());
        }
        for value in self.meta.log_scale_init {
            out.extend_from_slice(&value.to_le_bytes());
        }
        out.extend_from_slice(&self.meta.rms_eps.to_le_bytes());
        out.extend_from_slice(&self.meta.layernorm_eps.to_le_bytes());
        let flags = if self.meta.trained_with_rest_dihedrals {
            FLAG_TRAINED_WITH_REST_DIHEDRALS
        } else {
            0
        };
        out.extend_from_slice(&flags.to_le_bytes());
        out.extend_from_slice(blake3::hash(&payload).as_bytes());
        debug_assert_eq!(out.len(), CLOTHNET_HEADER_BYTES);
        out.extend_from_slice(&payload);
        out.extend_from_slice(&self.meta.dataset_manifest_blake3);
        out.extend_from_slice(&self.meta.train_steps.to_le_bytes());
        out.extend_from_slice(&self.meta.train_seed.to_le_bytes());
        write_string(&mut out, &self.meta.license);
        write_string(&mut out, &self.meta.notes);
        out
    }

    /// BLAKE3 of a whole weights file as 64 lowercase hex digits, the value a garment asset
    /// records for the model it references.
    #[must_use]
    pub fn file_hash_hex(bytes: &[u8]) -> String {
        blake3::hash(bytes).to_hex().to_string()
    }

    /// Decodes and validates a `.clothnet.bin` file.
    ///
    /// # Errors
    /// Returns [`ClothNetError::UnsupportedVersion`] for a newer format version and
    /// [`ClothNetError::Invalid`] for a malformed file, a wrong architecture or precision field, a
    /// non-finite weight, a payload that does not match the header hash, a disallowed license, or
    /// bytes after the trailer.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, ClothNetError> {
        let mut reader = Reader { bytes, at: 0 };
        let magic: [u8; 4] = reader.array("the header")?;
        if magic != CLOTHNET_MAGIC {
            return Err(ClothNetError::Invalid("file magic is not RCLN".into()));
        }
        let version = reader.u32("the header")?;
        if version > CLOTHNET_FORMAT_VERSION {
            return Err(ClothNetError::UnsupportedVersion(version));
        }
        if version == 0 {
            return Err(ClothNetError::Invalid("format version 0 does not exist".into()));
        }
        expect_field(
            "architecture_id",
            reader.u32("the header")?,
            CLOTHNET_ARCHITECTURE_ID as usize,
        )?;
        let precision = match reader.u32("the header")? {
            0 => ClothNetPrecision::F32,
            1 => ClothNetPrecision::F16,
            other => {
                return Err(ClothNetError::Invalid(format!(
                    "precision field is {other}, expected 0 (f32) or 1 (f16)"
                )));
            }
        };
        expect_field("input_dim", reader.u32("the header")?, NET_INPUT_DIM)?;
        expect_field("hidden_dim", reader.u32("the header")?, NET_HIDDEN_DIM)?;
        expect_field("mlp_dim", reader.u32("the header")?, NET_MLP_DIM)?;
        expect_field("output_dim", reader.u32("the header")?, NET_OUTPUT_DIM)?;
        expect_field("depth", reader.u32("the header")?, NET_DEPTH)?;
        expect_field("param_count", reader.u32("the header")?, NET_PARAM_COUNT)?;
        let log_scale_init = [
            reader.f32("the header")?,
            reader.f32("the header")?,
            reader.f32("the header")?,
        ];
        let rms_eps = reader.f32("the header")?;
        let layernorm_eps = reader.f32("the header")?;
        let flags = reader.u32("the header")?;
        if flags & !FLAG_TRAINED_WITH_REST_DIHEDRALS != 0 {
            return Err(ClothNetError::Invalid(format!(
                "header flags {flags:#x} set bits this build does not know"
            )));
        }
        let weights_blake3: [u8; 32] = reader.array("the header")?;

        let payload = reader.take(
            NET_PARAM_COUNT * precision.bytes_per_weight(),
            "the weight payload",
        )?;
        if *blake3::hash(payload).as_bytes() != weights_blake3 {
            return Err(ClothNetError::Invalid(
                "weight payload does not match the header weights_blake3".into(),
            ));
        }
        let values: Vec<f32> = match precision {
            ClothNetPrecision::F32 => {
                let (chunks, _) = payload.as_chunks::<4>();
                chunks.iter().map(|c| f32::from_le_bytes(*c)).collect()
            }
            ClothNetPrecision::F16 => {
                let (chunks, _) = payload.as_chunks::<2>();
                chunks
                    .iter()
                    .map(|c| f16_bits_to_f32(u16::from_le_bytes(*c)))
                    .collect()
            }
        };

        let dataset_manifest_blake3: [u8; 32] = reader.array("the trailer")?;
        let train_steps = reader.u64("the trailer")?;
        let train_seed = reader.u64("the trailer")?;
        let license = reader.string("the license string", 64)?;
        let notes = reader.string("the notes string", CLOTHNET_MAX_NOTES_BYTES)?;
        if reader.at != bytes.len() {
            return Err(ClothNetError::Invalid(format!(
                "{} bytes follow the trailer",
                bytes.len() - reader.at
            )));
        }

        Self::new(
            values,
            ClothNetMeta {
                precision,
                log_scale_init,
                rms_eps,
                layernorm_eps,
                trained_with_rest_dihedrals: flags & FLAG_TRAINED_WITH_REST_DIHEDRALS != 0,
                dataset_manifest_blake3,
                train_steps,
                train_seed,
                license,
                notes,
            },
        )
    }

    /// Decodes a weights file referenced by a garment asset, first checking that the BLAKE3 of
    /// the whole file equals `expected_blake3_hex` (64 hex digits, as stored in the garment's
    /// model reference).
    ///
    /// # Errors
    /// Returns [`ClothNetError::HashMismatch`] if the file hash differs from the recorded one,
    /// otherwise the errors of [`Self::from_bytes`].
    pub fn from_bytes_with_hash(bytes: &[u8], expected_blake3_hex: &str) -> Result<Self, ClothNetError> {
        let actual = Self::file_hash_hex(bytes);
        if !actual.eq_ignore_ascii_case(expected_blake3_hex) {
            return Err(ClothNetError::HashMismatch {
                expected: expected_blake3_hex.to_owned(),
                actual,
            });
        }
        Self::from_bytes(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tensor_table_sums_to_the_pinned_parameter_count() {
        let total: usize = TENSORS.iter().map(TensorSpec::len).sum();
        assert_eq!(total, NET_PARAM_COUNT);
        let mut offset = 0;
        for spec in &TENSORS {
            assert_eq!(spec.offset, offset, "{}", spec.name);
            assert!(!spec.is_empty(), "{}", spec.name);
            offset += spec.len();
        }
        assert_eq!(TENSORS[T_BLOCK_MLP_0_WEIGHT].name, "block.mlp.0.weight");
        assert_eq!(TENSORS[T_SCALE_HEAD_2_BIAS].name, "scale_head.2.bias");
        assert_eq!(TENSORS[T_SCALE_HEAD_2_BIAS].offset, 113_571);
    }

    #[test]
    fn binary16_conversion_rounds_to_nearest_even_and_round_trips() {
        assert_eq!(f32_to_f16_bits(0.0), 0x0000);
        assert_eq!(f32_to_f16_bits(-0.0), 0x8000);
        assert_eq!(f32_to_f16_bits(1.0), 0x3C00);
        assert_eq!(f32_to_f16_bits(-2.0), 0xC000);
        assert_eq!(f32_to_f16_bits(65_504.0), 0x7BFF);
        assert_eq!(f32_to_f16_bits(65_520.0), 0x7C00);
        assert_eq!(f32_to_f16_bits(f32::INFINITY), 0x7C00);
        assert_eq!(f32_to_f16_bits(f32::NAN) & 0x7C00, 0x7C00);
        assert_ne!(f32_to_f16_bits(f32::NAN) & 0x03FF, 0);
        // Smallest subnormal is 2^-24; half of it ties to even (zero), just above rounds up.
        assert_eq!(f32_to_f16_bits(5.960_464_5e-8), 0x0001);
        assert_eq!(f32_to_f16_bits(2.980_232_2e-8), 0x0000);
        assert_eq!(f32_to_f16_bits(2.980_233e-8), 0x0001);
        // 1 + 2^-11 lies halfway between 1 and the next binary16 value and ties to even.
        assert_eq!(f32_to_f16_bits(1.0 + 1.0 / 2048.0), 0x3C00);
        assert_eq!(f32_to_f16_bits(1.0 + 3.0 / 2048.0), 0x3C02);
        for bits in 0..=u16::MAX {
            let value = f16_bits_to_f32(bits);
            if value.is_nan() {
                continue;
            }
            assert_eq!(f32_to_f16_bits(value), bits, "bits {bits:#06x}");
        }
    }

    #[test]
    fn file_round_trip_keeps_every_field_at_both_precisions() {
        let base = ClothNetWeights::seeded_random(7);
        for precision in [ClothNetPrecision::F32, ClothNetPrecision::F16] {
            let weights = base.with_precision(precision).expect("finite weights");
            let bytes = weights.to_bytes();
            let expected_len = CLOTHNET_HEADER_BYTES
                + NET_PARAM_COUNT * precision.bytes_per_weight()
                + 32
                + 8
                + 8
                + 4
                + LICENSE_TEST_SEEDED_RANDOM.len().next_multiple_of(4)
                + 4;
            assert_eq!(bytes.len(), expected_len);
            assert!(bytes.len().is_multiple_of(4));
            let decoded = ClothNetWeights::from_bytes(&bytes).expect("round trip");
            assert_eq!(decoded, weights);
        }
    }

    #[test]
    fn decoder_rejects_damaged_files_with_the_documented_codes() {
        let weights = ClothNetWeights::seeded_random(11);
        let good = weights.to_bytes();

        let mut newer = good.clone();
        newer[4..8].copy_from_slice(&2u32.to_le_bytes());
        let err = ClothNetWeights::from_bytes(&newer).expect_err("newer version");
        assert_eq!(err.code(), "clothnet_unsupported_version");

        let mut wrong_width = good.clone();
        wrong_width[20..24].copy_from_slice(&128u32.to_le_bytes());
        let err = ClothNetWeights::from_bytes(&wrong_width).expect_err("wrong width");
        assert_eq!(err.code(), "clothnet_invalid");

        let mut flipped = good.clone();
        flipped[CLOTHNET_HEADER_BYTES + 100] ^= 0x01;
        let err = ClothNetWeights::from_bytes(&flipped).expect_err("payload hash");
        assert_eq!(err.code(), "clothnet_invalid");

        let mut trailing = good.clone();
        trailing.extend_from_slice(&[0; 4]);
        let err = ClothNetWeights::from_bytes(&trailing).expect_err("trailing bytes");
        assert_eq!(err.code(), "clothnet_invalid");

        let err = ClothNetWeights::from_bytes(&good[..good.len() - 1]).expect_err("truncated");
        assert_eq!(err.code(), "clothnet_invalid");

        let mut values = weights.values().to_vec();
        values[5] = f32::NAN;
        let err = ClothNetWeights::new(values, ClothNetMeta::default()).expect_err("non-finite");
        assert_eq!(err.code(), "clothnet_invalid");

        let err = ClothNetWeights::new(
            weights.values().to_vec(),
            ClothNetMeta {
                license: "CC-BY-NC-4.0".into(),
                ..ClothNetMeta::default()
            },
        )
        .expect_err("license");
        assert_eq!(err.code(), "clothnet_invalid");
    }
}
