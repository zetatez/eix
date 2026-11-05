# eix icon

The mark is a lowercase **e**: the initial of `eix`, and Euler's number. It is
drawn the way a bold sans draws an `e` -- a bowl with the mouth open at the
lower right and a crossbar that meets the bowl's outer edge -- rather than as a
circle with a line through it. Geometry and colors are flat, so it holds up
from 16 px to 1024 px.

| File | Use |
| --- | --- |
| `eix.svg` | Master, 1024 grid. Launcher icons 48 px and up, docs, README. |
| `eix-symbolic.svg` | Monochrome, `currentColor`. Panels, trays, symbolic themes. |
| `png/eix-*.png` | Rendered launcher sizes for hicolor. |
| `eix.icns` / `eix.ico` | macOS and Windows single-file bundles. |
| `preview.png` | The 512 px tile above a 16/24/32/48/64/128 px strip. |

Regenerate with `scripts/icons.sh` (`make icons`); it needs `rsvg-convert`,
`python3`, and ImageMagick for the `.ico`.

## Palette

Both colors are taken from the `dark-eix` TUI preset so the icon and the app
read as one product. Green is the preset's string color, the ink is its
background.

| Role | Color | Contrast |
| --- | --- | --- |
| Tile | `#80b979` | 2.3:1 against white, so the tile needs no rim |
| Glyph | `#171b1c` | 7.6:1 on the tile |

The swapped variant (dark tile `#171b1c`, green e) measures the same 7.6:1.
Blue and white are available as alternates (`#1e66f5` with `#fcfdfd`, and the
reverse) at 4.8:1.

## Geometry

On the 1024 grid, centered at `(512, 512)`, with the tile inset 32 and corner
radius 224:

- bowl radius `298` (outer diameter `720`, 70% of the grid), stroke `124`
- stroke is 17% of the x-height, the crossbar sits 14 units above center (52%)
- bowl starts at `2.7°` (the crossbar's lower edge) and runs 315° to `-42°`,
  leaving the mouth open at the lower right
- crossbar runs from `x=152.3` to `x=871.7`, flush with the bowl's outer edge

These ratios come from bold sans `e`s (Noto Sans, Liberation Sans, DejaVu Sans):
width/x-height `0.88-1.03`, stroke/x-height `0.16-0.19`, crossbar at `0.51-0.53`
of the x-height. One source serves every size; at 16 px the counter stays open
and the two strokes stay separate.
