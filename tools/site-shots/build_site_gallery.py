#!/usr/bin/env python3
"""Build web JPEGs, thumbnails, shots.md, and contact.html for website replacement shots.

Reads ``manifest.json`` inside ``--dir``. For every captured full-size PNG, writes:
- a JPEG at most ``--web-width`` pixels wide (quality 90, never upscaled, no annotations/watermarks);
  a shot with ``"web": false`` in the manifest, such as a print-size master, gets none,
- a 640-pixel-wide thumbnail under ``thumbs/``,
- ``shots.md`` (one-line table row per delivered image plus empty-slot explanations),
- ``contact.html`` (offline visual review sheet naming the old site image slot next to each).
"""

from __future__ import annotations

import argparse
import html
import json
from pathlib import Path
from PIL import Image


def resize_to_jpeg(src: Path, dst: Path, max_width: int, quality: int) -> tuple[int, int, int, int]:
    """Convert ``src`` PNG to an RGB JPEG scaled to at most ``max_width`` pixels wide."""
    with Image.open(src) as img:
        orig_w, orig_h = img.size
        rgb = img.convert("RGB")
        if orig_w > max_width:
            scale = max_width / float(orig_w)
            new_w = max_width
            new_h = max(1, round(orig_h * scale))
            rgb = rgb.resize((new_w, new_h), Image.Resampling.LANCZOS)
        else:
            new_w, new_h = orig_w, orig_h
        dst.parent.mkdir(parents=True, exist_ok=True)
        rgb.save(dst, format="JPEG", quality=quality, optimize=True, progressive=True)
        return orig_w, orig_h, new_w, new_h


def md_cell(text: str) -> str:
    """Escape pipe characters and newlines for single-line Markdown table rows."""
    return text.replace("|", "\\|").replace("\n", " ").strip()


def write_shots_md(shots: list[dict], empty_slots: list[dict], out_path: Path, title: str) -> None:
    """Write shots.md with one line per image covering every required metadata field."""
    lines = [
        f"# {title}",
        "",
        "Stills only. No text, captions, or overlays on any image.",
        "",
        "## Delivered Shots (One Line Per Image)",
        "",
        "| File | Web JPEG | Site Slot | Scene | Camera (pos -> target, FOV) | Time of Day | Profile | Commit SHA | Machine & GPU | Reproduce Command | Licence / Credit |",
        "|---|---|---|---|---|---|---|---|---|---|---|",
    ]
    for s in shots:
        dims = f"{s['width']}x{s['height']}"
        web = f"`{s['web_jpg']}` ({s['web_width']}x{s['web_height']}, q90)" if s["web_jpg"] else "none (master)"
        row = " | ".join(
            [
                md_cell(f"`{s['png']}` ({dims})"),
                md_cell(web),
                md_cell(f"`{s['slot']}`"),
                md_cell(s["scene"]),
                md_cell(s["camera"]),
                md_cell(s["time_of_day"]),
                md_cell(s["profile"]),
                md_cell(f"`{s['commit_sha']}`"),
                md_cell(s["machine_gpu"]),
                md_cell(f"`{s['command']}`"),
                md_cell(s["licence"]),
            ]
        )
        lines.append(f"| {row} |")

    if empty_slots:
        lines.extend(
            [
                "",
                "## Empty Slots (Cannot Meet Quality Bar With Engine-Own Assets / Settings Only)",
                "",
            ]
        )
        for slot in empty_slots:
            lines.append(f"- **`{slot['slot']}`** — {slot['reason']} **Fix needed:** {slot['fix_needed']}")

    lines.append("")
    out_path.write_text("\n".join(lines), encoding="utf-8")


def write_contact_html(shots: list[dict], empty_slots: list[dict], out_path: Path, title: str) -> None:
    """Write self-contained contact.html with thumbnails and old site slot labels."""
    cards: list[str] = []
    for idx, s in enumerate(shots, start=1):
        dims = f"{s['width']}x{s['height']}"
        web = "none (master)"
        if s["web_jpg"]:
            web = f'<a href="{html.escape(s["web_jpg"])}">{s["web_width"]}x{s["web_height"]} (q90)</a>'
        notes_html = (
            f'<div class="notes">{html.escape(s["notes"])}</div>' if s.get("notes") else ""
        )
        cards.append(
            f"""
    <article class="card">
      <a class="thumb-link" href="{html.escape(s['png'])}" target="_blank" rel="noopener">
        <img src="{html.escape(s['thumb'])}" alt="{html.escape(s['slot'])}: {html.escape(s['png'])}" loading="lazy">
      </a>
      <div class="meta">
        <div class="slot-banner">
          <span class="slot-badge">Site slot: {html.escape(s['slot'])}</span>
          <span class="old-slot">Replaces: {html.escape(s.get('replaces', s['slot']))}</span>
        </div>
        <div class="title-row">
          <span class="index">#{idx:02d}</span>
          <h2>{html.escape(s['png'])}</h2>
        </div>
        <div class="sub">
          <span><strong>Scene:</strong> {html.escape(s['scene'])}</span>
          <span><strong>Full PNG:</strong> <a href="{html.escape(s['png'])}">{dims}</a></span>
          <span><strong>Web JPEG:</strong> {web}</span>
          <span><strong>Profile:</strong> {html.escape(s['profile'])}</span>
          <span><strong>Time of Day:</strong> {html.escape(s['time_of_day'])}</span>
          <span><strong>Machine / GPU:</strong> {html.escape(s['machine_gpu'])}</span>
        </div>
        <div class="detail-line"><strong>Camera:</strong> {html.escape(s['camera'])}</div>
        <div class="detail-line"><strong>Licence / Credit:</strong> {html.escape(s['licence'])}</div>
        {notes_html}
        <details>
          <summary>Reproduce command ({html.escape(s['commit_sha'][:10])})</summary>
          <pre><code>{html.escape(s['command'])}</code></pre>
        </details>
      </div>
    </article>"""
        )

    empty_html = ""
    if empty_slots:
        items = []
        for slot in empty_slots:
            items.append(
                f"""
      <div class="empty-item">
        <div class="slot-badge empty-badge">Empty slot: {html.escape(slot['slot'])}</div>
        <p><strong>Why left empty:</strong> {html.escape(slot['reason'])}</p>
        <p><strong>Engine / content fix needed:</strong> {html.escape(slot['fix_needed'])}</p>
      </div>"""
            )
        empty_html = f"""
  <section class="empty-section">
    <h2>Empty Slots (Not Padded)</h2>
    <div class="empty-grid">{''.join(items)}
    </div>
  </section>"""

    doc = f"""<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>{html.escape(title)}</title>
  <style>
    :root {{
      --bg: #0f1216;
      --panel: #171c23;
      --border: #29313d;
      --text: #e6ebf2;
      --muted: #9aa5b5;
      --accent: #60a5fa;
      --warn: #f59e0b;
    }}
    * {{ box-sizing: border-box; }}
    body {{
      margin: 0;
      padding: 24px;
      background: var(--bg);
      color: var(--text);
      font-family: system-ui, -apple-system, Segoe UI, Roboto, sans-serif;
      line-height: 1.45;
    }}
    header {{
      max-width: 1700px;
      margin: 0 auto 24px;
      border-bottom: 1px solid var(--border);
      padding-bottom: 14px;
    }}
    header h1 {{ margin: 0 0 6px; font-size: 1.5rem; }}
    header p {{ margin: 0; color: var(--muted); font-size: 0.95rem; }}
    .grid {{
      max-width: 1700px;
      margin: 0 auto;
      display: grid;
      grid-template-columns: repeat(auto-fill, minmax(520px, 1fr));
      gap: 20px;
    }}
    .card {{
      background: var(--panel);
      border: 1px solid var(--border);
      border-radius: 10px;
      overflow: hidden;
      display: flex;
      flex-direction: column;
    }}
    .thumb-link {{ display: block; background: #000; }}
    .thumb-link img {{ display: block; width: 100%; height: auto; }}
    .meta {{ padding: 14px 16px 16px; display: flex; flex-direction: column; gap: 8px; }}
    .slot-banner {{ display: flex; flex-wrap: wrap; align-items: center; gap: 8px; }}
    .slot-badge {{
      display: inline-block;
      padding: 2px 9px;
      border-radius: 999px;
      font-size: 0.78rem;
      font-weight: 600;
      background: rgba(96, 165, 250, 0.16);
      color: var(--accent);
      border: 1px solid rgba(96, 165, 250, 0.4);
    }}
    .empty-badge {{
      background: rgba(245, 158, 11, 0.15);
      color: var(--warn);
      border-color: rgba(245, 158, 11, 0.4);
      margin-bottom: 6px;
    }}
    .old-slot {{ color: var(--muted); font-size: 0.85rem; }}
    .title-row {{ display: flex; align-items: baseline; gap: 8px; }}
    .index {{ color: var(--muted); font-family: ui-monospace, monospace; font-size: 0.85rem; }}
    .title-row h2 {{ margin: 0; font-size: 1.05rem; font-family: ui-monospace, monospace; }}
    .sub {{ display: flex; flex-wrap: wrap; gap: 6px 14px; font-size: 0.85rem; color: var(--muted); }}
    .sub a {{ color: var(--accent); text-decoration: none; }}
    .sub a:hover {{ text-decoration: underline; }}
    .detail-line {{ font-size: 0.85rem; color: var(--text); }}
    .notes {{ font-size: 0.85rem; color: #cbd5e1; background: rgba(255,255,255,0.03); padding: 8px 10px; border-radius: 6px; }}
    details summary {{ cursor: pointer; font-size: 0.82rem; color: var(--muted); }}
    pre {{
      margin: 6px 0 0;
      padding: 10px;
      background: #0b0e12;
      border: 1px solid var(--border);
      border-radius: 6px;
      overflow-x: auto;
      font-size: 0.78rem;
    }}
    .empty-section {{
      max-width: 1700px;
      margin: 32px auto 0;
      border-top: 1px solid var(--border);
      padding-top: 20px;
    }}
    .empty-section h2 {{ margin: 0 0 12px; font-size: 1.2rem; }}
    .empty-grid {{
      display: grid;
      grid-template-columns: repeat(auto-fill, minmax(380px, 1fr));
      gap: 14px;
    }}
    .empty-item {{
      background: var(--panel);
      border: 1px solid var(--border);
      border-radius: 8px;
      padding: 12px 14px;
      font-size: 0.88rem;
    }}
    .empty-item p {{ margin: 6px 0 0; color: #cbd5e1; }}
  </style>
</head>
<body>
  <header>
    <h1>{html.escape(title)}</h1>
    <p>Delivered shots: <strong>{len(shots)}</strong> | Empty slots (honestly unpadded): <strong>{len(empty_slots)}</strong> | Click any thumbnail to open the full-resolution PNG.</p>
  </header>
  <main class="grid">{''.join(cards)}
  </main>
  {empty_html}
</body>
</html>
"""
    out_path.write_text(doc, encoding="utf-8")


def main() -> int:
    parser = argparse.ArgumentParser(description="Build website replacement gallery outputs.")
    parser.add_argument("--dir", type=Path, required=True, help="Output directory with manifest.json and PNGs.")
    parser.add_argument("--web-width", type=int, default=1920, help="Widest web JPEG, pixels.")
    parser.add_argument("--title", default="Regia Engine Website Replacement Images", help="Heading of both pages.")
    args = parser.parse_args()

    out_dir: Path = args.dir
    manifest_path = out_dir / "manifest.json"
    data = json.loads(manifest_path.read_text(encoding="utf-8"))
    shots = data.get("shots", [])
    empty_slots = data.get("empty_slots", [])

    enriched: list[dict] = []
    for item in shots:
        png_path = out_dir / item["png"]
        if not png_path.is_file():
            raise FileNotFoundError(f"missing PNG: {png_path}")
        stem = png_path.stem
        thumb_rel = f"thumbs/{stem}.jpg"
        orig_w, orig_h, _, _ = resize_to_jpeg(png_path, out_dir / thumb_rel, 640, 86)
        web_name, web_w, web_h = None, 0, 0
        if item.get("web", True):
            web_name = f"{stem}.jpg"
            _, _, web_w, web_h = resize_to_jpeg(png_path, out_dir / web_name, args.web_width, 90)
        entry = dict(item)
        entry["width"] = orig_w
        entry["height"] = orig_h
        entry["web_jpg"] = web_name
        entry["web_width"] = web_w
        entry["web_height"] = web_h
        entry["thumb"] = thumb_rel
        enriched.append(entry)

    write_shots_md(enriched, empty_slots, out_dir / "shots.md", args.title)
    write_contact_html(enriched, empty_slots, out_dir / "contact.html", args.title)
    print(f"gallery: built {len(enriched)} shots + {len(empty_slots)} empty slots in {out_dir}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
