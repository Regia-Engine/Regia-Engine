#!/usr/bin/env bash
# Capture production website replacement stills on a hardware GPU (the test machine RTX 5080).
#
# Intended to run under `~/bin/rig-card.sh --no-prebuild` after building
# `cargo build --release --locked -p xtask --bin xtask --example site_shots`
# and fetching Khronos test assets via `xtask fetch-test-assets`.
set -euo pipefail

BIN="${1:?usage: capture_site_shots.sh <site_shots-bin> <khronos-assets-dir> <out-dir>}"
KHRONOS_DIR="${2:?usage: capture_site_shots.sh <site_shots-bin> <khronos-assets-dir> <out-dir>}"
OUT_DIR="${3:?usage: capture_site_shots.sh <site_shots-bin> <khronos-assets-dir> <out-dir>}"

mkdir -p "$OUT_DIR"
export REGIA_KHRONOS_ASSETS="$KHRONOS_DIR"

COMMON_ARGS=(
  --frames 96
  --eye=-10.4,1.20,-0.31
  --target=9.0,2.38,-0.31
  --fov-deg 57
  --sun-dir=-0.32,-0.92,-0.23
  --sun-color 1.0,0.92,0.80
  --sun-lux 120000
  --fog-density 0.0
  --nave-fog-density 0.0018
  --fog-anisotropy 0.80
  --auto-exposure
  --ev-comp 0.45
  --min-ev 9.8
  --max-ev 13.5
  --ddgi-intensity 2.3
  --shadow-contrast 0.72
  --highlight-contrast 0.78
  --contrast 1.08
  --saturation 1.08
  --wb-kelvin 6300
)

echo "=== [1/2] home-runtime Sponza nave (1920x1080, 96 settled frames) ==="
"$BIN" sponza --out "$OUT_DIR/home_runtime_sponza_1080p.png" --width 1920 --height 1080 "${COMMON_ARGS[@]}"

echo "=== [2/2] home-runtime Sponza nave (3840x2160, 96 settled frames) ==="
"$BIN" sponza --out "$OUT_DIR/home_runtime_sponza_4k.png" --width 3840 --height 2160 "${COMMON_ARGS[@]}"

ls -lh "$OUT_DIR"/home_runtime_sponza_*.png
