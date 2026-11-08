# eix icon

The mark is the **vim logo in vim's own three decisions**, lettered `Eix`: the
diamond silhouette, the green field with white lettering, and a wordmark that
mixes sizes -- a capital `E` carrying the mark with a smaller `ix` after it.

| Vim | eix |
| --- | --- |
| green diamond | `#019833`, vertices 44 in from each edge |
| white lettering | `#FFFFFF` |
| `VI` small, `M` large | `E` full size, `ix` at 58% of it |
| slanted wordmark | 11°, all three letters on one baseline |

The letters are Noto Sans Bold outlined to paths, so no font is needed at render
time. The group's bounding box is inscribed in the diamond rather than merely
centred: a centred box pushes its corners out through the diamond's edges.

| File | Use |
| --- | --- |
| `eix.svg` | Master, 1024 grid. Launcher icons 48 px and up, docs, README. |
| `eix-symbolic.svg` | Monochrome, `currentColor`. Panels, trays, symbolic themes. |
| `png/eix-*.png` | Rendered launcher sizes for hicolor. |
| `eix.icns` / `eix.ico` | macOS and Windows single-file bundles. |
| `preview.png` | The 512 px tile above a 16/24/32/48/64/128 px strip. |

The two SVGs are generated: `python3 scripts/icon-paths.py` outlines the word
from the font and inscribes it in the diamond (needs `fontTools`).
`scripts/icons.sh` (`make icons`) then renders the PNG/ICNS/ICO from them, and
needs `rsvg-convert`, `python3`, and ImageMagick for the `.ico`.

## Palette

Both colors are vim's, so the mark reads as the same family of tool:

| Role | Color | Contrast |
| --- | --- | --- |
| Field | `#019833` | 3.8:1 against white, so the diamond needs no rim |
| Wordmark | `#FFFFFF` | 3.8:1 on the field |

3.8:1 is below the 4.5:1 body-text floor and is the ratio vim's own logo
carries: this is a mark, not text. The lettering also sits at 32 px and up,
where the strokes are solid rather than antialiased.

## Geometry

On the 1024 grid, centered at `(512, 512)`:

- diamond vertices at `(512, 44)`, `(980, 512)`, `(512, 980)`, `(44, 512)`, so
  the half-diagonal is `468` and the shape touches 4.3% in from each edge
- the wordmark's upright bounding box is inscribed in that diamond:
  `|dx| + |dy| <= 468 - 16`, which works out to `543 x 361` (half-diagonal
  `452`), leaving a 16-unit margin that absorbs the outline's antialiasing
- `E` sets the size and `ix` follows at 58% of it, tracked +0.02 em so the pair
  clears the capital's lower arm instead of colliding with it
- the box is centered on the tile; the shear is `11°` about the baseline, and
  the outlines are flipped to SVG's y-down axis so the letters sit upright

The regenerated `eix-1024.png` has zero white pixels outside `|dx| + |dy| = 468`.
At 32 px the `E` still reads as an `E` and the `ix` as two letters; at 16 px the
`ix` collapses into a dot pair, which is why the mark is drawn for 32 px and up
even though the launcher set starts at 16 px. Vim's own logo loses its wordmark
at that size too.
