#!/usr/bin/env python3
"""Build the optional Regia Engine CJK and Indic script font pack (ADR-15348).

Sources (all SIL Open Font License 1.1; licence texts sit next to the pack):
  - Noto Sans CJK (v2.004, https://github.com/notofonts/noto-cjk):
    NotoSansCJK-Regular.ttc faces 0..4 (JP, KR, SC, TC).
  - Noto Sans Indic (v2.001, https://github.com/notofonts/noto-fonts):
    NotoSansDevanagari-Regular.ttf, NotoSansBengali-Regular.ttf,
    NotoSansTamil-Regular.ttf, NotoSansTelugu-Regular.ttf,
    NotoSansKannada-Regular.ttf, NotoSansMalayalam-Regular.ttf,
    NotoSansGujarati-Regular.ttf, NotoSansGurmukhi-Regular.ttf.

Indic fonts are copied unmodified so every GSUB/GPOS conjunct and mark table is
preserved intact. Each regional CJK face is extracted from the upstream TTC into
its own OpenType (.otf) file and subset to its standard regional character set
(JIS X 0208 Level 1 + full kana for JP; GB2312 Level 1 for SC; Big5 Level 1 +
Bopomofo for TC; KS X 1001 Hangul + Jamo + common Hanja for KR) with all layout
features (`*`) and name records kept.

Requires Python 3.10+ and fonttools >= 4.38.
"""

from __future__ import annotations

import argparse
import hashlib
import os
import shutil
from fontTools import ttLib
from fontTools.subset import Options, Subsetter

COMMON_CJK = (
    set(range(0x0020, 0x007F))
    | {0x00A0, 0x200B, 0x200C, 0x200D, 0x2010, 0x2013, 0x2014, 0x2018, 0x2019, 0x201C, 0x201D, 0x2026, 0x2027, 0x25CC}
    | set(range(0x3000, 0x3040))  # CJK Symbols and Punctuation
    | set(range(0xFF00, 0xFFF0))  # Halfwidth and Fullwidth Forms
)

KANA = set(range(0x3040, 0x3100)) | set(range(0x31F0, 0x3200))
BOPOMOFO = set(range(0x3100, 0x3130))
HANGUL_JAMO = set(range(0x1100, 0x1200)) | set(range(0x3130, 0x3190))


def decode_grid(encoding: str, hi_range: range, lo_range: range) -> set[int]:
    cps: set[int] = set()
    for hi in hi_range:
        for lo in lo_range:
            try:
                ch = bytes([hi, lo]).decode(encoding)
            except UnicodeDecodeError:
                continue
            if len(ch) == 1:
                cps.add(ord(ch))
    return cps


def jp_codepoints() -> set[int]:
    # JIS X 0208 Level 1 kanji (EUC-JP 0xB0A1..0xCFD3) + full Hiragana/Katakana + extra Joyo kanji
    level1 = decode_grid("euc_jp", range(0xB0, 0xD0), range(0xA1, 0xFF))
    extra_joyo = {ord(c) for c in "鬱曖彙椅茨咽淫唄怨媛艶旺岡臆俺苛牙瓦楷潰諧崖蓋骸柿顎葛釜鎌韓玩伎亀毀畿臼嗅巾僅錦惧串窟熊詣憬稽隙桁拳鍵舷股虎錮勾梗喉乞傲駒頃痕沙挫采塞埼柵刹拶斬恣摯餌鹿叱嫉腫呪袖羞蹴憧拭尻芯腎須裾凄醒脊戚煎羨腺詮箋膳狙遡曾爽痩踪捉足遜汰唾堆戴誰旦綻緻酎貼嘲捗椎爪鶴諦溺填妬賭藤瞳頓貪丼那奈謎鍋匂虹捻罵剝箸氾汎阪斑眉膝肘阜訃蔽餅璧蔑哺蜂貌頰睦勃昧枕蜜冥麺冶弥闇喩湧妖瘍沃拉辣藍覧璃慄侶瞭瑠呂賄脇拉"}
    return COMMON_CJK | KANA | level1 | extra_joyo


def sc_codepoints() -> set[int]:
    # GB2312 Level 1 hanzi (0xB0A1..0xD7F9)
    level1 = decode_grid("gb2312", range(0xB0, 0xD8), range(0xA1, 0xFF))
    return COMMON_CJK | level1


def tc_codepoints() -> set[int]:
    # Big5 Level 1 common hanzi (0xA440..0xC67E)
    lo_vals = list(range(0x40, 0x7F)) + list(range(0xA1, 0xFF))
    cps: set[int] = set()
    for hi in range(0xA4, 0xC7):
        for lo in lo_vals:
            if hi == 0xC6 and lo > 0x7E:
                continue
            try:
                ch = bytes([hi, lo]).decode("big5")
            except UnicodeDecodeError:
                continue
            if len(ch) == 1:
                cps.add(ord(ch))
    # Ensure key Hong Kong / Taiwan UI characters are present
    extra_tc = {ord(c) for c in "繁體臺灣歡迎設定選擇儲存畫面檔案系統語言字型渲染測試世界你好"}
    return COMMON_CJK | BOPOMOFO | cps | extra_tc


def kr_codepoints() -> set[int]:
    # KS X 1001 Hangul syllables (0xB0A1..0xC8FE) + common Hanja (0xCAA1..0xD2FE)
    hangul = decode_grid("euc_kr", range(0xB0, 0xC9), range(0xA1, 0xFF))
    hanja = decode_grid("euc_kr", range(0xCA, 0xD3), range(0xA1, 0xFF))
    extra_kr = {ord(c) for c in "한국어설정화면저장파일열기닫기언어테스트세계안녕감사합니다漢字韓國語"}
    return COMMON_CJK | HANGUL_JAMO | hangul | hanja | extra_kr


INDIC_FILES = [
    "NotoSansDevanagari-Regular.ttf",
    "NotoSansBengali-Regular.ttf",
    "NotoSansTamil-Regular.ttf",
    "NotoSansTelugu-Regular.ttf",
    "NotoSansKannada-Regular.ttf",
    "NotoSansMalayalam-Regular.ttf",
    "NotoSansGujarati-Regular.ttf",
    "NotoSansGurmukhi-Regular.ttf",
]


def make_subset_options() -> Options:
    opts = Options()
    opts.layout_features = ["*"]
    opts.name_IDs = ["*"]
    opts.name_languages = ["*"]
    opts.glyph_names = False
    opts.hinting = False
    opts.recalc_bounds = True
    opts.recalc_average_width = True
    opts.drop_tables += ["DSIG"]
    return opts


def sha256_hex(path: str) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(65536), b""):
            h.update(chunk)
    return h.hexdigest()


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--cjk-ttc", required=True, help="Path to NotoSansCJK-Regular.ttc")
    ap.add_argument("--indic-dir", required=True, help="Directory holding NotoSans<Script>-Regular.ttf")
    ap.add_argument("--out", required=True, help="Output directory (font-packs/script-coverage)")
    args = ap.parse_args()

    os.makedirs(args.out, exist_ok=True)

    cjk_specs = [
        (0, "NotoSansCJKjp-Regular.otf", jp_codepoints()),
        (2, "NotoSansCJKsc-Regular.otf", sc_codepoints()),
        (3, "NotoSansCJKtc-Regular.otf", tc_codepoints()),
        (1, "NotoSansCJKkr-Regular.otf", kr_codepoints()),
    ]

    for face_idx, out_name, wanted in cjk_specs:
        font = ttLib.TTFont(args.cjk_ttc, fontNumber=face_idx)
        cmap = font.getBestCmap()
        keep = sorted(cp for cp in wanted if cp in cmap)
        opts = make_subset_options()
        sub = Subsetter(opts)
        sub.populate(unicodes=keep)
        sub.subset(font)
        out_path = os.path.join(args.out, out_name)
        font.save(out_path)
        size = os.path.getsize(out_path)
        print(f"{out_name}: face={face_idx}, cps={len(keep)}, bytes={size} ({size // 1024} KiB), sha256={sha256_hex(out_path)[:16]}")

    for name in INDIC_FILES:
        src = os.path.join(args.indic_dir, name)
        dst = os.path.join(args.out, name)
        shutil.copyfile(src, dst)
        size = os.path.getsize(dst)
        print(f"{name}: copied unmodified, bytes={size} ({size // 1024} KiB), sha256={sha256_hex(dst)[:16]}")

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
