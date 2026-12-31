#!/usr/bin/env python3
"""Build web JPEGs, thumbnails, contact.html, and shots.md from captured PNGs.

Reads `manifest.json` inside `--dir`, converts each full-size PNG into a
1920-pixel-wide JPEG (quality 90) and a contact-sheet thumbnail, and writes
`contact.html` and `shots.md`. Images are never annotated or watermarked.
"""

from __future__ import annotations

import argparse
import html
import json
from pathlib import Path
from PIL import Image


def resize_to_jpeg(src: Path, dst: Path, target_width: int, quality: int) -> tuple[int, int]:
    """Convert `src` PNG to an RGB JPEG scaled to `target_width` (never upscaled)."""
    with Image.open(src) as img:
        orig_w, orig_h = img.size
        rgb = img.convert("RGB")
        if orig_w > target_width:
            scale = target_width / float(orig_w)
            new_h = max(1, round(orig_h * scale))
            rgb = rgb.resize((target_width, new_h), Image.Resampling.LANCZOS)
        dst.parent.mkdir(parents=True, exist_ok=True)
        rgb.save(dst, format="JPEG", quality=quality, optimize=True, progressive=True)
        return orig_w, orig_h


def build_contact_html(entries: list[dict], top8_ids: set[str], out_path: Path) -> None:
    """Write a self-contained offline HTML contact sheet for visual review."""
    categories = []
    for item in entries:
        cat = item.get("category", "General")
        if cat not in categories:
            categories.append(cat)

    cards_html = []
    for idx, item in enumerate(entries, start=1):
        shot_id = item["id"]
        png_name = item["png"]
        jpg_name = item["web_jpg"]
        thumb_rel = item["thumb"]
        dims = f"{item['width']}x{item['height']}"
        web_dims = f"{item['web_width']}x{item['web_height']}"
        sample = item["sample"]
        category = item.get("category", "General")
        settings = item["settings"]
        command = item["command"]
        is_top = shot_id in top8_ids
        top_reason = item.get("top8_reason", "")

        badge = '<span class="badge">Top 8</span>' if is_top else ""
        reason_block = (
            f'<div class="reason">{html.escape(top_reason)}</div>'
            if is_top and top_reason
            else ""
        )

        cards_html.append(
            f"""
    <article class="card" data-category="{html.escape(category)}" data-top="{'1' if is_top else '0'}">
      <a class="thumb-link" href="{html.escape(png_name)}" target="_blank" rel="noopener">
        <img src="{html.escape(thumb_rel)}" alt="{html.escape(shot_id)}" loading="lazy">
      </a>
      <div class="meta">
        <div class="title-row">
          <span class="index">#{idx:02d}</span>
          <h2>{html.escape(png_name)}</h2>
          {badge}
        </div>
        <div class="sub">
          <span><strong>Sample:</strong> {html.escape(sample)}</span>
          <span><strong>Category:</strong> {html.escape(category)}</span>
          <span><strong>Full PNG:</strong> <a href="{html.escape(png_name)}">{dims}</a></span>
          <span><strong>Web JPEG:</strong> <a href="{html.escape(jpg_name)}">{web_dims} (q90)</a></span>
        </div>
        {reason_block}
        <div class="settings"><strong>Settings:</strong> {html.escape(settings)}</div>
        <details>
          <summary>Reproduce command</summary>
          <pre><code>{html.escape(command)}</code></pre>
        </details>
      </div>
    </article>"""
        )

    filter_buttons = [
        '<button class="filter active" data-filter="all">All (' + str(len(entries)) + ")</button>",
        '<button class="filter" data-filter="top8">Top 8 (' + str(len(top8_ids)) + ")</button>",
    ]
    for cat in categories:
        count = sum(1 for e in entries if e.get("category", "General") == cat)
        filter_buttons.append(
            f'<button class="filter" data-filter="{html.escape(cat)}">{html.escape(cat)} ({count})</button>'
        )

    doc = f"""<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>Regia Engine Beauty Shot Candidates</title>
  <style>
    :root {{
      --bg: #111317;
      --panel: #191d24;
      --border: #2a313d;
      --text: #e6ebf2;
      --muted: #9aa5b5;
      --accent: #5fa8ff;
      --gold: #eab308;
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
      max-width: 1800px;
      margin: 0 auto 20px;
      display: flex;
      flex-wrap: wrap;
      justify-content: space-between;
      align-items: baseline;
      gap: 12px;
      border-bottom: 1px solid var(--border);
      padding-bottom: 14px;
    }}
    header h1 {{ margin: 0; font-size: 1.5rem; font-weight: 600; }}
    header p {{ margin: 0; color: var(--muted); font-size: 0.95rem; }}
    .filters {{
      max-width: 1800px;
      margin: 0 auto 20px;
      display: flex;
      flex-wrap: wrap;
      gap: 8px;
    }}
    .filter {{
      background: var(--panel);
      color: var(--text);
      border: 1px solid var(--border);
      border-radius: 6px;
      padding: 6px 12px;
      cursor: pointer;
      font-size: 0.88rem;
    }}
    .filter.active {{
      border-color: var(--accent);
      color: var(--accent);
      background: #1a2636;
    }}
    .grid {{
      max-width: 1800px;
      margin: 0 auto;
      display: grid;
      grid-template-columns: repeat(auto-fill, minmax(420px, 1fr));
      gap: 18px;
    }}
    .card {{
      background: var(--panel);
      border: 1px solid var(--border);
      border-radius: 10px;
      overflow: hidden;
      display: flex;
      flex-direction: column;
    }}
    .card.hidden {{ display: none; }}
    .thumb-link {{
      display: block;
      background: #0a0c0f;
      aspect-ratio: 16 / 9;
      overflow: hidden;
    }}
    .thumb-link img {{
      width: 100%;
      height: 100%;
      object-fit: cover;
      display: block;
    }}
    .meta {{
      padding: 12px 14px 14px;
      display: flex;
      flex-direction: column;
      gap: 8px;
      font-size: 0.88rem;
    }}
    .title-row {{
      display: flex;
      align-items: center;
      gap: 8px;
      flex-wrap: wrap;
    }}
    .index {{ color: var(--muted); font-family: monospace; }}
    .title-row h2 {{
      margin: 0;
      font-size: 0.96rem;
      font-family: ui-monospace, SFMono-Regular, Menlo, monospace;
      word-break: break-all;
    }}
    .badge {{
      background: rgba(234, 179, 8, 0.16);
      color: var(--gold);
      border: 1px solid rgba(234, 179, 8, 0.45);
      border-radius: 999px;
      padding: 1px 8px;
      font-size: 0.75rem;
      font-weight: 600;
    }}
    .sub {{
      display: flex;
      flex-wrap: wrap;
      gap: 6px 14px;
      color: var(--muted);
    }}
    .sub strong {{ color: var(--text); font-weight: 500; }}
    .sub a {{ color: var(--accent); text-decoration: none; }}
    .sub a:hover {{ text-decoration: underline; }}
    .reason {{
      color: #fde68a;
      background: rgba(234, 179, 8, 0.08);
      border-left: 3px solid var(--gold);
      padding: 5px 9px;
      border-radius: 4px;
      font-size: 0.84rem;
    }}
    .settings {{ color: var(--muted); }}
    .settings strong {{ color: var(--text); font-weight: 500; }}
    details summary {{
      cursor: pointer;
      color: var(--accent);
      font-size: 0.83rem;
      user-select: none;
    }}
    pre {{
      margin: 6px 0 0;
      padding: 8px 10px;
      background: #0d1015;
      border: 1px solid var(--border);
      border-radius: 6px;
      overflow-x: auto;
      font-size: 0.78rem;
      color: #cbd5e1;
      white-space: pre-wrap;
      word-break: break-word;
    }}
  </style>
</head>
<body>
  <header>
    <h1>Regia Engine — Beauty Shot Candidates</h1>
    <p>{len(entries)} full-resolution stills (PNG + 1920w web JPEG q90). Click any image to open the full PNG.</p>
  </header>
  <nav class="filters">
    {"".join(filter_buttons)}
  </nav>
  <main class="grid">
    {"".join(cards_html)}
  </main>
  <script>
    const buttons = document.querySelectorAll(".filter");
    const cards = document.querySelectorAll(".card");
    buttons.forEach((btn) => {{
      btn.addEventListener("click", () => {{
        buttons.forEach((b) => b.classList.remove("active"));
        btn.classList.add("active");
        const mode = btn.dataset.filter;
        cards.forEach((card) => {{
          const show =
            mode === "all" ||
            (mode === "top8" && card.dataset.top === "1") ||
            card.dataset.category === mode;
          card.classList.toggle("hidden", !show);
        }});
      }});
    }});
  </script>
</body>
</html>
"""
    out_path.write_text(doc, encoding="utf-8")


def build_shots_md(entries: list[dict], top8: list[dict], out_path: Path) -> None:
    """Write shots.md with the Top 8 picks and the full candidate list."""
    lines = [
        "# Regia Engine Beauty Shot Candidates",
        "",
        f"Total candidates: **{len(entries)}** stills (full-size PNG + 1920-wide JPEG at quality 90).",
        "All images are clean renders with no text, captions, or overlays.",
        "",
        "## Top 8 Picks",
        "",
    ]
    for rank, item in enumerate(top8, start=1):
        lines.append(
            f"{rank}. **`{item['png']}`** ({item['sample']}, {item['width']}x{item['height']}) — {item['top8_reason']}"
        )

    lines.extend(["", "## All Candidates", ""])
    for idx, item in enumerate(entries, start=1):
        lines.extend(
            [
                f"### {idx:02d}. `{item['png']}`",
                f"- **Web JPEG:** `{item['web_jpg']}` ({item['web_width']}x{item['web_height']}, quality 90)",
                f"- **Full PNG:** `{item['png']}` ({item['width']}x{item['height']})",
                f"- **Sample:** `{item['sample']}` ({item.get('category', 'General')})",
                f"- **Settings:** {item['settings']}",
                f"- **Reproduce:** `{item['command']}`",
                "",
            ]
        )

    out_path.write_text("\n".join(lines), encoding="utf-8")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--dir", type=Path, required=True, help="Directory holding manifest.json and PNGs")
    parser.add_argument("--web-width", type=int, default=1920, help="Target width for web JPEGs")
    parser.add_argument("--web-quality", type=int, default=90, help="JPEG quality for web exports")
    parser.add_argument("--thumb-width", type=int, default=640, help="Target width for contact-sheet thumbnails")
    args = parser.parse_args()

    out_dir = args.dir
    manifest_path = out_dir / "manifest.json"
    data = json.loads(manifest_path.read_text(encoding="utf-8"))
    shots = data["shots"]
    top8_spec = data.get("top8", [])
    top8_map = {item["id"]: item["reason"] for item in top8_spec}

    processed = []
    for item in shots:
        png_path = out_dir / item["png"]
        if not png_path.is_file():
            raise FileNotFoundError(f"missing PNG listed in manifest: {png_path}")
        stem = png_path.stem
        web_jpg_name = f"{stem}.jpg"
        thumb_rel = f"thumbs/{stem}.jpg"
        orig_w, orig_h = resize_to_jpeg(png_path, out_dir / web_jpg_name, args.web_width, args.web_quality)
        resize_to_jpeg(png_path, out_dir / thumb_rel, args.thumb_width, 85)
        with Image.open(out_dir / web_jpg_name) as web_img:
            web_w, web_h = web_img.size

        entry = dict(item)
        entry["width"] = orig_w
        entry["height"] = orig_h
        entry["web_jpg"] = web_jpg_name
        entry["web_width"] = web_w
        entry["web_height"] = web_h
        entry["thumb"] = thumb_rel
        if item["id"] in top8_map:
            entry["top8_reason"] = top8_map[item["id"]]
        processed.append(entry)

    top8_entries = []
    by_id = {e["id"]: e for e in processed}
    for spec in top8_spec:
        if spec["id"] in by_id:
            top8_entries.append(by_id[spec["id"]])

    build_contact_html(processed, set(top8_map.keys()), out_dir / "contact.html")
    build_shots_md(processed, top8_entries, out_dir / "shots.md")
    print(f"wrote {len(processed)} web JPEGs, thumbnails, contact.html, and shots.md under {out_dir}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
