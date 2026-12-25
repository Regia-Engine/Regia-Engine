#!/usr/bin/env bash
# Capture Batch 1 headless GPU beauty shots (3840x2160 / 2560x1440) on a hardware GPU.
#
# Intended to run under `rig-card.sh --no-prebuild` after building the release binaries in
# a build slot. Every temporal render runs enough settled frames (32 to 64) for cloud
# reprojection, DDGI/SSGI, auto-exposure, and TAAU history to converge before saving PNGs.
set -euo pipefail

TARGET_DIR="${1:?usage: capture_batch1.sh <target-release-dir> <out-dir>}"
OUT_DIR="${2:?usage: capture_batch1.sh <target-release-dir> <out-dir>}"
WORK_DIR="${OUT_DIR}/_work_batch1"

mkdir -p "$OUT_DIR" "$WORK_DIR"

echo "=== [1/8] sky_lab (3840x2160, 4 times of day / cloud presets) ==="
"$TARGET_DIR/sky_lab" --frames 32 --every 32 --size 3840x2160 \
  --from fair --to fair --start-hour 6.2 --end-hour 6.2 \
  --out "$WORK_DIR/sky_sunrise"
cp -f "$WORK_DIR/sky_sunrise/frame_0031.png" "$OUT_DIR/sky_sunrise_fair.png"

"$TARGET_DIR/sky_lab" --frames 32 --every 32 --size 3840x2160 \
  --from fair --to fair --start-hour 9.5 --end-hour 9.5 \
  --out "$WORK_DIR/sky_morning"
cp -f "$WORK_DIR/sky_morning/frame_0031.png" "$OUT_DIR/sky_morning_cumulus.png"

"$TARGET_DIR/sky_lab" --frames 32 --every 32 --size 3840x2160 \
  --from broken --to broken --start-hour 12.5 --end-hour 12.5 \
  --out "$WORK_DIR/sky_noon"
cp -f "$WORK_DIR/sky_noon/frame_0031.png" "$OUT_DIR/sky_noon_broken.png"

"$TARGET_DIR/sky_lab" --frames 32 --every 32 --size 3840x2160 \
  --from fair --to fair --start-hour 17.65 --end-hour 17.65 \
  --out "$WORK_DIR/sky_sunset"
cp -f "$WORK_DIR/sky_sunset/frame_0031.png" "$OUT_DIR/sky_sunset_dramatic.png"

echo "=== [2/8] look_r2 procedural landscapes (3840x2160, 64 settled frames) ==="
for pair in \
  "dusk_vista:landscape_mars_dusk.png" \
  "switchbacks_wide:landscape_mars_canyon_wide.png" \
  "tunnel_interior:lighting_tunnel_interior.png" \
  "cockpit:landscape_europa_jupiter.png" \
  "bore_twelve_close:landscape_europa_ice_crest.png"
do
  shot="${pair%%:*}"
  dest="${pair##*:}"
  "$TARGET_DIR/look_r2" --out "$WORK_DIR/look_r2" --shot "$shot" \
    --width 3840 --height 2160 --frames 64 --res 2049
  cp -f "$WORK_DIR/look_r2/${shot}.png" "$OUT_DIR/${dest}"
done

cat > "$WORK_DIR/mars_dusk_cams.txt" <<'EOF'
# Low-sun Mars mesa framing over procedural terrain.
mars_mesas_dusk_low -240 28 -350 -360 48 -460 48
EOF
"$TARGET_DIR/look_r2" --out "$WORK_DIR/look_r2_custom" --shot dusk_vista \
  --cameras "$WORK_DIR/mars_dusk_cams.txt" --width 3840 --height 2160 --frames 64 --res 2049
cp -f "$WORK_DIR/look_r2_custom/mars_mesas_dusk_low.png" "$OUT_DIR/landscape_mars_mesas_dusk_low.png"

echo "=== [3/8] default_look procedural defaults (3840x2160, 60 settled frames) ==="
"$TARGET_DIR/default_look" --out "$WORK_DIR/default_look" --width 3840 --height 2160 --frames 60
cp -f "$WORK_DIR/default_look/props_on_snow.png" "$OUT_DIR/lighting_props_snow.png"
cp -f "$WORK_DIR/default_look/vehicle_in_air.png" "$OUT_DIR/vehicle_hover_craft.png"
cp -f "$WORK_DIR/default_look/wide_vista.png" "$OUT_DIR/landscape_snow_vista.png"

echo "=== [4/8] scatter_shots procedural rock scatter (3840x2160, 60 settled frames) ==="
"$TARGET_DIR/scatter_shots" --out "$WORK_DIR/scatter" --width 3840 --height 2160 --frames 60 --res 2049
cp -f "$WORK_DIR/scatter/bore_twelve_wide_on.png" "$OUT_DIR/terrain_rock_scatter_europa.png"

echo "=== [5/8] vis_stress 150k GPU-driven instances (3840x2160, 60 warmup + 60 frames) ==="
REGIA_CLI="$TARGET_DIR/regia" "$TARGET_DIR/vis_stress" \
  --no-heroes --instances 150000 --size 3840x2160 \
  --warmup 60 --frames 60 --dolly-frames 0 --held-only \
  --project "$WORK_DIR/vis_project" --png-dir "$WORK_DIR/vis_png"
cp -f "$WORK_DIR/vis_png/stress_held_vis.png" "$OUT_DIR/dense_instancing_150k.png"

echo "=== [6/8] terrain_lab foliage wind (3840x2160) ==="
"$TARGET_DIR/terrain_lab" --foliage-wind "$WORK_DIR/foliage" --size 3840x2160
cp -f "$WORK_DIR/foliage/gust.png" "$OUT_DIR/foliage_pine_wood_gust.png"

echo "=== [7/8] render_lab real-time + path-traced lighting close-ups (3840x2160 / 2560x1440) ==="
"$TARGET_DIR/render_lab" pt material_grid --spp 64 --bounces 6 \
  --width 3840 --height 2160 --out "$WORK_DIR/render_lab_pt4k"
"$TARGET_DIR/render_lab" pt clustered_lights --spp 64 --bounces 4 \
  --width 3840 --height 2160 --out "$WORK_DIR/render_lab_pt4k"
"$TARGET_DIR/render_lab" pt cornell --spp 512 --bounces 8 \
  --width 2560 --height 1440 --out "$WORK_DIR/render_lab_pt"

cp -f "$WORK_DIR/render_lab_pt4k/material_grid_rt.png" "$OUT_DIR/lighting_pbr_material_grid.png"
cp -f "$WORK_DIR/render_lab_pt4k/clustered_lights_rt.png" "$OUT_DIR/lighting_clustered_lights.png"
cp -f "$WORK_DIR/render_lab_pt/cornell_pt.png" "$OUT_DIR/lighting_cornell_boxes_pt.png"

echo "=== [8/8] vfx_lab volumetric explosion and smoke sheets (3840x2160) ==="
"$TARGET_DIR/vfx_lab" --crash-sheets "$WORK_DIR/vfx_crash" 3840 2160
cp -f "$WORK_DIR/vfx_crash/crash_full_near_001.20s.png" "$OUT_DIR/vfx_fireball_explosion.png"
cp -f "$WORK_DIR/vfx_crash/crash_full_near_003.00s.png" "$OUT_DIR/vfx_blast_surge.png"
cp -f "$WORK_DIR/vfx_crash/crash_full_near_060.00s.png" "$OUT_DIR/vfx_smoke_column_tall.png"

echo "=== BATCH 1 CAPTURE COMPLETE ==="
ls -lh "$OUT_DIR"/*.png
