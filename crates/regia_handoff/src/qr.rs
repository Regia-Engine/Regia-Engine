// SPDX-License-Identifier: MPL-2.0
//! QR symbol for a pairing URI. The module grid is the source; RGBA is built here.

use crate::error::HandoffError;

/// Dark and light modules of one QR symbol, row-major, without a quiet zone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QrModules {
    /// Modules on one side.
    pub size: usize,
    /// `true` where the module is dark. Length is `size * size`.
    pub dark: Vec<bool>,
}

/// RGBA8 image of a symbol, including the quiet zone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QrImage {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Row-major RGBA8. Dark is black, light is white, both opaque.
    pub rgba: Vec<u8>,
}

impl QrModules {
    /// Encode `data` as a QR symbol.
    pub fn encode(data: &str) -> Result<Self, HandoffError> {
        let code = qrcode::QrCode::new(data.as_bytes()).map_err(|err| HandoffError::Qr(err.to_string()))?;
        let size = code.width();
        let cells = size
            .checked_mul(size)
            .ok_or_else(|| HandoffError::Qr("size".to_string()))?;
        let mut dark = Vec::with_capacity(cells);
        for y in 0..size {
            for x in 0..size {
                dark.push(code[(x, y)] == qrcode::types::Color::Dark);
            }
        }
        Ok(Self { size, dark })
    }

    /// `true` when module `(x, y)` is dark. Out of range is light.
    pub fn is_dark(&self, x: usize, y: usize) -> bool {
        if x >= self.size || y >= self.size {
            return false;
        }
        let Some(index) = y.checked_mul(self.size).and_then(|row| row.checked_add(x)) else {
            return false;
        };
        self.dark.get(index).copied().unwrap_or(false)
    }

    /// Rasterize at `scale` pixels per module with `quiet_zone` modules of margin.
    ///
    /// `scale` must be 1..=64. `quiet_zone` must be 0..=32.
    pub fn to_rgba(&self, scale: u32, quiet_zone: u32) -> Result<QrImage, HandoffError> {
        if scale == 0 || scale > 64 {
            return Err(HandoffError::Qr("scale".to_string()));
        }
        if quiet_zone > 32 {
            return Err(HandoffError::Qr("quiet zone".to_string()));
        }
        let modules = u32::try_from(self.size).map_err(|_| HandoffError::Qr("size".to_string()))?;
        let margin = quiet_zone
            .checked_mul(2)
            .ok_or_else(|| HandoffError::Qr("quiet zone".to_string()))?;
        let side = modules
            .checked_add(margin)
            .ok_or_else(|| HandoffError::Qr("size".to_string()))?;
        let dim = side
            .checked_mul(scale)
            .ok_or_else(|| HandoffError::Qr("size".to_string()))?;
        let dim_px = usize::try_from(dim).map_err(|_| HandoffError::Qr("size".to_string()))?;
        let pixels = dim_px
            .checked_mul(dim_px)
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(|| HandoffError::Qr("size".to_string()))?;
        let mut rgba = vec![255u8; pixels];
        for y in 0..self.size {
            for x in 0..self.size {
                if self.is_dark(x, y) {
                    paint_dark(&mut rgba, dim, x, y, scale, quiet_zone)?;
                }
            }
        }
        Ok(QrImage {
            width: dim,
            height: dim,
            rgba,
        })
    }

    /// A text picture of the modules. Two characters per module, so a terminal cell stays square.
    pub fn to_ascii(&self) -> String {
        let mut out = String::new();
        for y in 0..self.size {
            for x in 0..self.size {
                if self.is_dark(x, y) {
                    out.push_str("██");
                } else {
                    out.push_str("  ");
                }
            }
            out.push('\n');
        }
        out
    }
}

fn paint_dark(
    rgba: &mut [u8],
    dim: u32,
    x: usize,
    y: usize,
    scale: u32,
    quiet_zone: u32,
) -> Result<(), HandoffError> {
    let x0 = (u32::try_from(x).map_err(|_| HandoffError::Qr("size".to_string()))? + quiet_zone) * scale;
    let y0 = (u32::try_from(y).map_err(|_| HandoffError::Qr("size".to_string()))? + quiet_zone) * scale;
    for row in 0..scale {
        for col in 0..scale {
            let px = x0 + col;
            let py = y0 + row;
            if px >= dim || py >= dim {
                return Err(HandoffError::Qr("size".to_string()));
            }
            let py_px = usize::try_from(py).map_err(|_| HandoffError::Qr("size".to_string()))?;
            let dim_px = usize::try_from(dim).map_err(|_| HandoffError::Qr("size".to_string()))?;
            let px_px = usize::try_from(px).map_err(|_| HandoffError::Qr("size".to_string()))?;
            let index = py_px
                .checked_mul(dim_px)
                .and_then(|row| row.checked_add(px_px))
                .and_then(|n| n.checked_mul(4))
                .ok_or_else(|| HandoffError::Qr("size".to_string()))?;
            let Some(pixel) = rgba.get_mut(index..index + 4) else {
                return Err(HandoffError::Qr("size".to_string()));
            };
            pixel.copy_from_slice(&[0, 0, 0, 255]);
        }
    }
    Ok(())
}
