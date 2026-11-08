# eix icon

The mark is a lowercase **e** on a **diamond**, drawn in the vim mark's
language: one flat field, one ink letter, no gradient, rim or shadow. The `e` is
the initial of `eix` and Euler's number; the diamond is the editor lineage vim
established, and it holds a wider field at 16 px than a rounded square, whose
corners vanish into antialiasing at that size.

The letter is Noto Sans Bold outlined to a path, not a geometric construction:
a bowl with the mouth open at the lower right and a crossbar that meets the
bowl's outer edge. It is sheared 11° so it leans with the diamond the way vim's
word leans.

| File | Use |
| --- | --- |
| `eix.svg` | Master, 1024 grid. Launcher icons 48 px and up, docs, README. |
| `eix-symbolic.svg` | Monochrome, `currentColor`. Panels, trays, symbolic themes. |
| `png/eix-*.png` | Rendered launcher sizes for hicolor. |
| `eix.icns` / `eix.ico` | macOS and Windows single-file bundles. |
| `preview.png` | The 512 px tile above a 16/24/32/48/64/128 px strip. |

The two SVGs are generated: `python3 scripts/icon-paths.py` outlines the letter
from the font and inscribes it in the diamond (needs `fontTools`).
`scripts/icons.sh` (`make icons`) then renders the PNG/ICNS/ICO from them, and
needs `rsvg-convert`, `python3`, and ImageMagick for the `.ico`.

## Palette

Both colors are taken from the `dark-eix` TUI preset so the icon and the app
read as one product. Green is the preset's string color, the ink is its
background.

| Role | Color | Contrast |
| --- | --- | --- |
| Field | `#80b979` | 2.3:1 against white, so the diamond needs no rim |
| Glyph | `#171b1c` | 7.6:1 on the tile |

The swapped variant (dark tile `#171b1c`, green e) measures the same 7.6:1.
Blue and white are available as alternates (`#1e66f5` with `#fcfdfd`, and the
reverse) at 4.8:1.

## Geometry

On the 1024 grid, centered at `(512, 512)`:

- diamond vertices at `(512, 44)`, `(980, 512)`, `(512, 980)`, `(44, 512)`, so
  the half-diagonal is `468` and the shape touches 4.3% in from each edge
- the letter's upright bounding box is inscribed in that diamond:
  `|dx| + |dy| <= 468 - 14`, which works out to `439 x 469` (half-diagonal
  `454`), leaving a 14-unit margin that absorbs the outline's antialiasing
- the box is centered on the tile, and the shear is `11°` about its center

The inscription is what keeps the counters inside the field: a box that is
merely centered on the diamond pushes its corners out through the edges. The
regenerated `eix-1024.png` has zero ink pixels outside `|dx| + |dy| = 468`; at
16 px the `e` still reads as an `e`, which a three-letter wordmark did not
(every letter landed in the same 2-3 pixel bowl).
