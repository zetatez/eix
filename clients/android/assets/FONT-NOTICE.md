# Fonts used by the eix Android client

Nothing is bundled. egui ships Latin-only fonts, so Chinese text would render
as missing-glyph boxes; the app therefore loads a face from the platform at
startup (`install_cjk_font` in `src/ui.rs`).

| Property | Value |
| --- | --- |
| File | `/system/fonts/NotoSansCJK-Regular.ttc` |
| Face index | 2 (`Noto Sans CJK SC`, Simplified Chinese) |
| Family | Noto Sans CJK / Source Han Sans, Regular |
| Version (face name id 5) | `Version 2.004;hotconv 1.0.118;makeotfexe 2.5.65603` |
| Copyright | © 2014-2021 Adobe (http://www.adobe.com/), with Reserved Font Name 'Source' |
| License | SIL Open Font License 1.1 (http://scripts.sil.org/OFL) |
| Distribution | Shipped by Android / the device vendor, not by this repository |

If the file is absent, `install_cjk_font` returns `false`, the app falls back to
egui's bundled fonts, and only Chinese characters are affected. A development
host path (`/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc`, same face index)
is tried second so the same code path is exercised by the test suite.
