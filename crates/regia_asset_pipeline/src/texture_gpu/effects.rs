// SPDX-License-Identifier: MPL-2.0
//! The texture effects and the integer passes they become on both backends.

use serde::{Deserialize, Serialize};

use super::{TextureGpuError, codes};

/// The largest [`BoxBlur::radius`].
pub const MAX_BLUR_RADIUS: u32 = 32;
/// The most effects one chain may hold.
pub const MAX_EFFECTS: usize = 64;

/// Which channels an effect changes, written as their letters (`"rgb"`, `"a"`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ChannelMask {
    /// Change red.
    pub r: bool,
    /// Change green.
    pub g: bool,
    /// Change blue.
    pub b: bool,
    /// Change alpha.
    pub a: bool,
}

impl ChannelMask {
    /// Red, green and blue.
    pub const RGB: Self = Self {
        r: true,
        g: true,
        b: true,
        a: false,
    };

    fn words(self) -> [u32; 4] {
        [self.r, self.g, self.b, self.a].map(u32::from)
    }
}

impl Default for ChannelMask {
    fn default() -> Self {
        Self::RGB
    }
}

impl TryFrom<String> for ChannelMask {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        let mut mask = Self {
            r: false,
            g: false,
            b: false,
            a: false,
        };
        for letter in text.chars() {
            let channel = match letter {
                'r' => &mut mask.r,
                'g' => &mut mask.g,
                'b' => &mut mask.b,
                'a' => &mut mask.a,
                _ => return Err(format!("channels `{text}`: `{letter}` is not one of r, g, b, a")),
            };
            if std::mem::replace(channel, true) {
                return Err(format!("channels `{text}`: `{letter}` is named twice"));
            }
        }
        if text.is_empty() {
            return Err("channels is empty; name at least one of r, g, b, a".into());
        }
        Ok(mask)
    }
}

impl From<ChannelMask> for String {
    fn from(mask: ChannelMask) -> Self {
        [(mask.r, 'r'), (mask.g, 'g'), (mask.b, 'b'), (mask.a, 'a')]
            .into_iter()
            .filter_map(|(on, letter)| on.then_some(letter))
            .collect()
    }
}

/// A linear remap of `in_black..=in_white` to `out_black..=out_white`, values in 0..=1. Values
/// outside the input range are clamped to it; `out_black` above `out_white` reverses the ramp.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Levels {
    /// The input value that becomes `out_black`.
    pub in_black: f32,
    /// The input value that becomes `out_white`; above `in_black`.
    pub in_white: f32,
    /// The output at `in_black`.
    pub out_black: f32,
    /// The output at `in_white`.
    pub out_white: f32,
    /// The channels to remap.
    pub channels: ChannelMask,
}

impl Default for Levels {
    fn default() -> Self {
        Self {
            in_black: 0.0,
            in_white: 1.0,
            out_black: 0.0,
            out_white: 1.0,
            channels: ChannelMask::RGB,
        }
    }
}

/// A named input channel of [`ChannelPick`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PickedChannel {
    /// Red.
    R,
    /// Green.
    G,
    /// Blue.
    B,
    /// Alpha.
    A,
    /// Rec. 709 luma of red, green and blue.
    Luma,
}

/// What one output channel of [`Channels`] holds: a number in 0..=1 or an input channel.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ChannelPick {
    /// The same value everywhere.
    Constant(f32),
    /// An input channel.
    Channel(PickedChannel),
}

/// Each output channel from an input channel or a constant. A channel left out keeps its value.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Channels {
    /// The new red.
    pub r: ChannelPick,
    /// The new green.
    pub g: ChannelPick,
    /// The new blue.
    pub b: ChannelPick,
    /// The new alpha.
    pub a: ChannelPick,
}

impl Default for Channels {
    fn default() -> Self {
        Self {
            r: ChannelPick::Channel(PickedChannel::R),
            g: ChannelPick::Channel(PickedChannel::G),
            b: ChannelPick::Channel(PickedChannel::B),
            a: ChannelPick::Channel(PickedChannel::A),
        }
    }
}

/// The average of a square of `2 * radius + 1` texels, over all four channels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BoxBlur {
    /// Texels on each side, at most [`MAX_BLUR_RADIUS`]; 0 changes nothing.
    pub radius: u32,
    /// Read across the opposite edge (a tiling texture) instead of repeating the edge texel.
    #[serde(default)]
    pub wrap: bool,
}

/// One texture effect. In JSON the `effect` field names it: `{"effect": "invert", "channels": "rgb"}`.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "effect", rename_all = "snake_case", deny_unknown_fields)]
pub enum TextureEffect {
    /// `1 - v` in the named channels.
    Invert {
        /// The channels to invert.
        #[serde(default)]
        channels: ChannelMask,
    },
    /// A linear remap.
    Levels(Levels),
    /// Reorder, copy or fill channels.
    Channels(Channels),
    /// A box blur.
    BoxBlur(BoxBlur),
}

/// What one [`Pass`] does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PassKind {
    Invert,
    Levels,
    Channels,
    BlurX,
    BlurY,
}

impl PassKind {
    /// The `kind` value of `texture-effect.wgsl`.
    pub(super) fn code(self) -> u32 {
        match self {
            Self::Invert => 0,
            Self::Levels => 1,
            Self::Channels => 2,
            Self::BlurX => 3,
            Self::BlurY => 4,
        }
    }
}

/// The parameters of one dispatch, the same numbers for both backends. `select` and `values` hold
/// what `EffectParams` in `texture-effect.wgsl` documents.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Pass {
    pub(super) kind: PassKind,
    pub(super) radius: u32,
    pub(super) select: [u32; 4],
    pub(super) values: [u32; 4],
}

/// A value in 0..=1 as a unorm16.
fn unorm16(name: &str, value: f32) -> Result<u32, TextureGpuError> {
    if value.is_finite() && (0.0..=1.0).contains(&value) {
        Ok((f64::from(value) * 65535.0).round() as u32)
    } else {
        Err(TextureGpuError::new(
            codes::BAD_EFFECT,
            format!("{name} is {value}; it must be in 0..=1"),
        ))
    }
}

/// The passes of `effects`, in order.
pub(super) fn passes(effects: &[TextureEffect]) -> Result<Vec<Pass>, TextureGpuError> {
    let bad = |message: String| TextureGpuError::new(codes::BAD_EFFECT, message);
    if effects.len() > MAX_EFFECTS {
        return Err(bad(format!(
            "{} effects in one chain; the most is {MAX_EFFECTS}",
            effects.len()
        )));
    }
    let mut out = Vec::with_capacity(effects.len() * 2);
    for effect in effects {
        match effect {
            TextureEffect::Invert { channels } => out.push(Pass {
                kind: PassKind::Invert,
                radius: 0,
                select: channels.words(),
                values: [0; 4],
            }),
            TextureEffect::Levels(levels) => {
                let values = [
                    unorm16("in_black", levels.in_black)?,
                    unorm16("in_white", levels.in_white)?,
                    unorm16("out_black", levels.out_black)?,
                    unorm16("out_white", levels.out_white)?,
                ];
                if values[1] <= values[0] {
                    return Err(bad(format!(
                        "in_white ({}) must be above in_black ({})",
                        levels.in_white, levels.in_black
                    )));
                }
                out.push(Pass {
                    kind: PassKind::Levels,
                    radius: 0,
                    select: levels.channels.words(),
                    values,
                });
            }
            TextureEffect::Channels(channels) => {
                let mut pass = Pass {
                    kind: PassKind::Channels,
                    radius: 0,
                    select: [0; 4],
                    values: [0; 4],
                };
                for (i, pick) in [channels.r, channels.g, channels.b, channels.a]
                    .into_iter()
                    .enumerate()
                {
                    match pick {
                        ChannelPick::Channel(channel) => pass.select[i] = channel as u32,
                        ChannelPick::Constant(value) => {
                            pass.select[i] = 5;
                            pass.values[i] = unorm16("a channel constant", value)?;
                        }
                    }
                }
                out.push(pass);
            }
            TextureEffect::BoxBlur(blur) => {
                if blur.radius > MAX_BLUR_RADIUS {
                    return Err(bad(format!(
                        "blur radius {} is above {MAX_BLUR_RADIUS}",
                        blur.radius
                    )));
                }
                if blur.radius > 0 {
                    for kind in [PassKind::BlurX, PassKind::BlurY] {
                        out.push(Pass {
                            kind,
                            radius: blur.radius,
                            select: [u32::from(blur.wrap), 0, 0, 0],
                            values: [0; 4],
                        });
                    }
                }
            }
        }
    }
    Ok(out)
}
