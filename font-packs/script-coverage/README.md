# Optional CJK and Indic Script Font Pack (`script-coverage`)

Optional OFL-1.1 font pack for CJK (`ja`, `zh-Hans`, `zh-Hant`, `ko`) and Indic
(`hi`, `mr`, `ne`, `bn`, `as`, `ta`, `te`, `kn`, `ml`, `gu`, `pa`) script coverage in
both the Regia Editor and runtime game UI (ADR-15348).

- **Not in the base download:** None of these files are compiled into `regia` or `regia_editor`.
- **Editor installation:** Install from the Localization panel's Script Font Pack section (or via
  the `editor.script_fonts` agent method). Installed fonts are added to both the editor's egui
  fallback chain and the viewport's `TextSystem`.
- **Selective export:** `regia package` inspects the project's locales and copies only the pack
  fonts (and OFL notices) required by those locales into `assets/fonts/script-pack/`.
- **Rebuilding:** Run `python3 build_pack.py --cjk-ttc <NotoSansCJK-Regular.ttc> --indic-dir <noto-ttf-dir> --out .`.
