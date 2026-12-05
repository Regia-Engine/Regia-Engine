#!/usr/bin/env python3
"""Measure an M20 third_person screenshot.

The builder cannot look at images. This checks the pixels:

  * not black
  * a fox-coloured character in the lower middle of the frame, with the sky
    band above it mostly clear of that colour (the camera is framing the body,
    not sitting inside it)
  * HUD glyphs: bright pixels in the top strip
  * a file whose name contains ``split`` must show that framing in BOTH halves
    (orange fox on the left, blue fox on the right). A centre-only cluster is
    not enough, and one half full of fur fails the sky-band check.

No Pillow: the sample writes 8-bit RGBA PNG, decoded here with zlib.

Usage: measure_screenshot.py IMAGE [IMAGE ...]
Exit 0 when every image passes, 1 otherwise. One JSON object per image on stdout.
"""

from __future__ import annotations

import json
import struct
import sys
import zlib


def _paeth(a: int, b: int, c: int) -> int:
    p = a + b - c
    pa, pb, pc = abs(p - a), abs(p - b), abs(p - c)
    if pa <= pb and pa <= pc:
        return a
    if pb <= pc:
        return b
    return c


def decode_png(path: str) -> tuple[int, int, bytes]:
    """Return width, height, and tightly packed RGB bytes (row-major)."""
    data = open(path, "rb").read()
    if data[:8] != b"\x89PNG\r\n\x1a\n":
        raise SystemExit(f"{path}: not a PNG")
    offset = 8
    width = height = 0
    color_type = -1
    bit_depth = 0
    interlace = 0
    idat = bytearray()
    while offset + 8 <= len(data):
        (length,) = struct.unpack(">I", data[offset : offset + 4])
        kind = data[offset + 4 : offset + 8]
        chunk = data[offset + 8 : offset + 8 + length]
        offset += 12 + length
        if kind == b"IHDR":
            width, height, bit_depth, color_type, _, _, interlace = struct.unpack(">IIBBBBB", chunk)
        elif kind == b"IDAT":
            idat.extend(chunk)
        elif kind == b"IEND":
            break
    if interlace != 0 or bit_depth != 8 or color_type not in (2, 6):
        raise SystemExit(f"{path}: need non-interlaced 8-bit RGB or RGBA, got {bit_depth=} {color_type=} {interlace=}")
    channels = 4 if color_type == 6 else 3
    raw = zlib.decompress(bytes(idat))
    stride = width * channels
    expected = (stride + 1) * height
    if len(raw) < expected:
        raise SystemExit(f"{path}: inflated {len(raw)} bytes, want {expected}")
    rgb = bytearray(width * height * 3)
    prev = bytearray(stride)
    src = 0
    for y in range(height):
        filt = raw[src]
        src += 1
        row = bytearray(raw[src : src + stride])
        src += stride
        if filt == 1:
            for x in range(stride):
                left = row[x - channels] if x >= channels else 0
                row[x] = (row[x] + left) & 255
        elif filt == 2:
            for x in range(stride):
                row[x] = (row[x] + prev[x]) & 255
        elif filt == 3:
            for x in range(stride):
                left = row[x - channels] if x >= channels else 0
                row[x] = (row[x] + ((left + prev[x]) // 2)) & 255
        elif filt == 4:
            for x in range(stride):
                left = row[x - channels] if x >= channels else 0
                up = prev[x]
                up_left = prev[x - channels] if x >= channels else 0
                row[x] = (row[x] + _paeth(left, up, up_left)) & 255
        elif filt != 0:
            raise SystemExit(f"{path}: bad PNG filter {filt}")
        prev = row
        for x in range(width):
            i = (y * width + x) * 3
            j = x * channels
            rgb[i : i + 3] = row[j : j + 3]
    return width, height, bytes(rgb)


def _orange(r: int, g: int, b: int) -> bool:
    # Lit Fox fur (base 0.85, 0.5, 0.2) after the forward pass at the sample's
    # fixed EV 12.7 with flat ambient: warm but desaturated (r ≈ g, r ≫ b).
    # Rejects the sky/ground (b ≥ r) and the HUD (near-grey).
    return r > 110 and r > b + 25 and g > 30 and b < 160


def _blue(r: int, g: int, b: int) -> bool:
    # Player 1 fur (base 0.8, 0.3, 0.72 — magenta): r and b both high, g low.
    # The old blue tint was indistinguishable from the sky clear colour.
    return r > 120 and b > 110 and r > g + 40 and b > g + 30


def _fraction(rgb: bytes, width: int, height: int, x0: int, x1: int, y0: int, y1: int, pred) -> float:
    if x1 <= x0 or y1 <= y0:
        return 0.0
    hit = 0
    total = 0
    for y in range(max(0, y0), min(height, y1), 2):
        row = y * width
        for x in range(max(0, x0), min(width, x1), 2):
            i = (row + x) * 3
            r, g, b = rgb[i], rgb[i + 1], rgb[i + 2]
            total += 1
            if pred(r, g, b):
                hit += 1
    return hit / total if total else 0.0


def _bright(rgb: bytes, width: int, height: int, x0: int, x1: int, y0: int, y1: int) -> int:
    count = 0
    for y in range(max(0, y0), min(height, y1)):
        row = y * width
        for x in range(max(0, x0), min(width, x1)):
            i = (row + x) * 3
            r, g, b = rgb[i], rgb[i + 1], rgb[i + 2]
            if 0.2126 * r + 0.7152 * g + 0.0722 * b > 180:
                count += 1
    return count


def _mean_std(rgb: bytes, width: int, height: int) -> tuple[float, float]:
    total = 0.0
    samples = 0
    step = 4
    vals = []
    for y in range(0, height, step):
        row = y * width
        for x in range(0, width, step):
            i = (row + x) * 3
            lum = 0.2126 * rgb[i] + 0.7152 * rgb[i + 1] + 0.0722 * rgb[i + 2]
            vals.append(lum)
            total += lum
            samples += 1
    mean = total / max(1, samples)
    var = sum((v - mean) ** 2 for v in vals) / max(1, samples)
    return mean, var**0.5


def measure(path: str) -> dict:
    width, height, rgb = decode_png(path)
    mean, std = _mean_std(rgb, width, height)
    split = "split" in path.replace("\\", "/").lower()

    def band(x0: float, x1: float, y0: float, y1: float, pred) -> float:
        return _fraction(
            rgb,
            width,
            height,
            int(width * x0),
            int(width * x1),
            int(height * y0),
            int(height * y1),
            pred,
        )

    # Body band is below the horizon; sky band is the clear area above the fox.
    # A camera inside the mesh paints fur into the sky band and blows the body
    # fraction well past a framed character.
    if split:
        left_body = band(0.05, 0.45, 0.45, 0.82, _orange)
        left_sky = band(0.08, 0.42, 0.18, 0.40, _orange)
        right_body = band(0.55, 0.95, 0.45, 0.82, _blue)
        right_sky = band(0.58, 0.92, 0.18, 0.40, _blue)
        right_orange = band(0.55, 0.95, 0.45, 0.82, _orange)
        # gameplay.png's framed fox is ~16% of its body window. A camera sitting
        # inside the mesh (the old player-1 start, on player 0's +Z boom) fills
        # ~30% of the left half and must fail. Both halves are required.
        checks = {
            "not_black": std > 3.0 and mean > 4.0,
            # Split-screen panes are half as wide, so each fox covers less of its body
            # window than the single view's ~16% (split_screen.png measures 0.034 left and
            # 0.028 right; the right camera is still easing onto its boom when the capture
            # fires). The floors sit at ~0.6x those measurements: a missing or tiny fox
            # fails, and the 0.22 ceiling still fails a camera sitting inside the mesh.
            "left_fox_framed": 0.020 <= left_body <= 0.22 and left_sky < 0.02,
            "right_fox_framed": 0.017 <= right_body <= 0.22 and right_sky < 0.02 and right_orange < right_body,
        }
        detail = {
            "left_orange": round(left_body, 4),
            "left_sky_orange": round(left_sky, 4),
            "right_blue": round(right_body, 4),
            "right_sky_blue": round(right_sky, 4),
            "right_orange": round(right_orange, 4),
        }
    else:
        body = band(1 / 3, 2 / 3, 0.48, 0.84, _orange)
        sky = band(0.30, 0.70, 0.16, 0.40, _orange)
        checks = {
            "not_black": std > 3.0 and mean > 4.0,
            "fox_framed": 0.012 <= body <= 0.35 and sky < 0.015,
        }
        detail = {"orange": round(body, 4), "sky_orange": round(sky, 4)}

    glyphs = _bright(rgb, width, height, 0, int(width * 0.45), 0, max(4, int(height * 0.12)))
    checks["hud_text_present"] = 40 <= glyphs <= 8000
    return {
        "path": path,
        "size": [width, height],
        "frame_mean": round(mean, 2),
        "frame_std": round(std, 2),
        "hud_bright_pixels": glyphs,
        "detail": detail,
        "checks": checks,
        "pass": all(checks.values()),
    }


def main(argv: list[str]) -> int:
    if len(argv) < 2:
        print(__doc__, file=sys.stderr)
        return 2
    ok = True
    for path in argv[1:]:
        result = measure(path)
        print(json.dumps(result))
        ok = ok and result["pass"]
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv))
