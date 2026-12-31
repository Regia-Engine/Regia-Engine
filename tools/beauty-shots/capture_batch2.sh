#!/usr/bin/env bash
# Capture Batch 2 agent-driven samples and the Regia editor (1920x1080 and 2560x1440).
#
# Uses `capture_agent_sample.py` to launch each sample with a private agent endpoint,
# raise the render profile where supported, wait for temporal convergence, and capture
# full-resolution PNGs through `seeing.screenshot`.
set -euo pipefail

REPO_DIR="${1:?usage: capture_batch2.sh <repo-dir> <target-release-dir> <out-dir>}"
TARGET_DIR="${2:?usage: capture_batch2.sh <repo-dir> <target-release-dir> <out-dir>}"
OUT_DIR="${3:?usage: capture_batch2.sh <repo-dir> <target-release-dir> <out-dir>}"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
DRIVER="${SCRIPT_DIR}/capture_agent_sample.py"
REGIA_BIN="${TARGET_DIR}/regia"
WORK_DIR="${OUT_DIR}/_work_batch2"

mkdir -p "$OUT_DIR" "$WORK_DIR"

# Default to hardware GPU presentation on Xvfb (set BEAUTY_XVFB_LAVAPIPE=1 to force lavapipe).
LVP_FLAG=()
if [ "${BEAUTY_XVFB_LAVAPIPE:-0}" = "1" ]; then
  LVP_FLAG=(--lavapipe)
fi

echo "=== [1/7] procgen_biomes (river water + forest + meadow, 3840x2160 offscreen via agent) ==="
python3 "$DRIVER" \
  --regia-bin "$REGIA_BIN" \
  --bin "$TARGET_DIR/procgen_biomes" \
  --project "$REPO_DIR/samples/procgen_biomes" \
  --cwd "$REPO_DIR" \
  --arg=--window \
  --xvfb "1280x720" "${LVP_FLAG[@]}" \
  --call 'render.set_profile={"preset":"desktop_ultra"}' \
  --settle-secs 6.0 \
  --warmup-shots 1 \
  --screenshot-params '{"target":"offscreen","width":3840,"height":2160,"hud":false,"timeout_ms":180000}' \
  --out "$OUT_DIR/procgen_biomes_river.png" \
  --log "$WORK_DIR/procgen_biomes.log" || echo "warn: procgen_biomes capture failed"

echo "=== [2/7] procgen_roads (procedural road network, 3840x2160 offscreen via agent) ==="
python3 "$DRIVER" \
  --regia-bin "$REGIA_BIN" \
  --bin "$TARGET_DIR/procgen_roads" \
  --project "$REPO_DIR/samples/procgen_roads" \
  --cwd "$REPO_DIR" \
  --arg=--window \
  --xvfb "1280x720" "${LVP_FLAG[@]}" \
  --call 'render.set_profile={"preset":"desktop_ultra"}' \
  --settle-secs 6.0 \
  --warmup-shots 1 \
  --screenshot-params '{"target":"offscreen","width":3840,"height":2160,"hud":false,"timeout_ms":180000}' \
  --out "$OUT_DIR/procgen_roads_network.png" \
  --log "$WORK_DIR/procgen_roads.log" || echo "warn: procgen_roads capture failed"

echo "=== [3/7] procgen_open_world (streamed procedural world, 3840x2160 offscreen via agent) ==="
python3 "$DRIVER" \
  --regia-bin "$REGIA_BIN" \
  --bin "$TARGET_DIR/procgen_open_world" \
  --project "$REPO_DIR/samples/procgen_open_world" \
  --cwd "$REPO_DIR" \
  --arg=--window \
  --xvfb "1280x720" "${LVP_FLAG[@]}" \
  --call 'render.set_profile={"preset":"desktop_ultra"}' \
  --settle-secs 8.0 \
  --warmup-shots 1 \
  --screenshot-params '{"target":"offscreen","width":3840,"height":2160,"hud":false,"timeout_ms":180000}' \
  --out "$OUT_DIR/procgen_open_world_vista.png" \
  --log "$WORK_DIR/procgen_open_world.log" || echo "warn: procgen_open_world capture failed"

echo "=== [4/7] vehicle_lab (car + hovercraft on track, 3840x2160 offscreen via agent) ==="
python3 "$DRIVER" \
  --regia-bin "$REGIA_BIN" \
  --bin "$TARGET_DIR/vehicle_lab" \
  --project "$REPO_DIR/samples/vehicle_lab" \
  --cwd "$REPO_DIR" \
  --xvfb "1280x720" "${LVP_FLAG[@]}" \
  --settle-secs 4.0 \
  --warmup-shots 1 \
  --screenshot-params '{"target":"offscreen","width":3840,"height":2160,"hud":false,"timeout_ms":180000}' \
  --out "$OUT_DIR/vehicle_lab_track.png" \
  --log "$WORK_DIR/vehicle_lab.log" || echo "warn: vehicle_lab capture failed"

echo "=== [5/7] third_person (character level, 3840x2160 offscreen via agent) ==="
python3 "$DRIVER" \
  --regia-bin "$REGIA_BIN" \
  --bin "$TARGET_DIR/third_person" \
  --project "$REPO_DIR/samples/third_person" \
  --cwd "$REPO_DIR" \
  --arg=--skip-title \
  --xvfb "1280x720" "${LVP_FLAG[@]}" \
  --call 'render.set_profile={"preset":"desktop_ultra"}' \
  --settle-secs 4.0 \
  --warmup-shots 1 \
  --screenshot-params '{"target":"offscreen","width":3840,"height":2160,"hud":false,"timeout_ms":180000}' \
  --out "$OUT_DIR/character_third_person.png" \
  --log "$WORK_DIR/third_person.log" || echo "warn: third_person capture failed"

echo "=== [6/7] ui_gallery (runtime UI gallery, 2560x1440 via agent) ==="
python3 "$DRIVER" \
  --regia-bin "$REGIA_BIN" \
  --bin "$TARGET_DIR/ui_gallery" \
  --project "$REPO_DIR/samples/ui_gallery" \
  --cwd "$REPO_DIR" \
  --xvfb "2560x1440" "${LVP_FLAG[@]}" \
  --settle-secs 3.0 \
  --warmup-shots 1 \
  --screenshot-params '{"target":"ui","width":2560,"height":1440,"timeout_ms":180000}' \
  --out "$OUT_DIR/ui_gallery_showcase.png" \
  --log "$WORK_DIR/ui_gallery.log" || echo "warn: ui_gallery capture failed"

echo "=== [7/7] regia-editor with scene open at 1920x1080 and 2560x1440 ==="
EDITOR_PROJ="${OUT_DIR}/RegiaShowcase"
rm -rf "$EDITOR_PROJ"
mkdir -p "$EDITOR_PROJ/assets"
cat > "$EDITOR_PROJ/Regia.toml" <<'EOF'
[project]
name = "RegiaShowcase"
id = "dev.regia.showcase"
version = "0.1.0"
build_number = 1
engine = "0.9.2"
startup_level = ""
organization = "Regia Engine"
EOF
cp "${SCRIPT_DIR}/editor_showcase_level.ron" "$EDITOR_PROJ/assets/courtyard.level.ron"

python3 "$DRIVER" \
  --regia-bin "$REGIA_BIN" \
  --bin "$TARGET_DIR/regia-editor" \
  --project "$EDITOR_PROJ" \
  --cwd "$EDITOR_PROJ" \
  --arg=--project --arg "$EDITOR_PROJ" \
  --arg=--normal-mode \
  --xvfb "1920x1080" "${LVP_FLAG[@]}" \
  --editor-window-size "1920x1080" \
  --call 'editor.open_level={"path":"assets/courtyard.level.ron"}' \
  --select-name "HeroGoldSphere" \
  --settle-secs 4.0 \
  --warmup-shots 1 \
  --screenshot-params '{"timeout_ms":180000}' \
  --out "$OUT_DIR/editor_1080p.png" \
  --log "$WORK_DIR/editor_1920x1080.log" || echo "warn: editor 1920x1080 capture failed"

python3 "$DRIVER" \
  --regia-bin "$REGIA_BIN" \
  --bin "$TARGET_DIR/regia-editor" \
  --project "$EDITOR_PROJ" \
  --cwd "$EDITOR_PROJ" \
  --arg=--project --arg "$EDITOR_PROJ" \
  --arg=--normal-mode \
  --xvfb "2560x1440" "${LVP_FLAG[@]}" \
  --editor-window-size "2560x1440" \
  --call 'editor.open_level={"path":"assets/courtyard.level.ron"}' \
  --call 'editor.camera_step={"step":"orbit_down"}' \
  --select-name "HeroGoldSphere" \
  --settle-secs 4.0 \
  --warmup-shots 1 \
  --screenshot-params '{"timeout_ms":180000}' \
  --out "$OUT_DIR/editor_1440p.png" \
  --log "$WORK_DIR/editor_2560x1440.log" || echo "warn: editor 2560x1440 capture failed"
rm -rf "$EDITOR_PROJ"

echo "=== BATCH 2 CAPTURE COMPLETE ==="
ls -lh "$OUT_DIR"/*.png
