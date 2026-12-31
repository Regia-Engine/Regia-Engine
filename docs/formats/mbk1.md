# MBK1 map image (v1)

New family (ADR-15461), suffix `.mbk`, registry `mbk1`. Unorm16 and float mesh maps use
this header. Unorm8 maps stay PNG. Version 1 stores no version word.

## Layout

| Offset | Size | Field |
|---|---|---|
| 0 | 4 | Magic `MBK1` |
| 4 | 4 | Width in texels, little-endian `u32` (`1..=8192`) |
| 8 | 4 | Height in texels, little-endian `u32` (`1..=8192`) |
| 12 | 4 | Channel count, little-endian `u32` (`1..=4`) |
| 16 | payload | Packed samples |

The payload length is `width * height * channels * sample_bytes`. `sample_bytes` is 2
(unorm16) or 4 (float). Nothing else follows the payload. A later version adds a version
word and bumps `mbk1`.
