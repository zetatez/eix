# eix icon

The mark is the **vim logo in vim's own three decisions**, lettered `eix`:
the diamond silhouette, the green field with white lettering, and the wordmark's
size order -- the leading letters small, the last one large, the way vim sets
`VI` small and `M` large.

| Vim | eix |
| --- | --- |
| green diamond | `#019833`, vertices 44 in from each edge |
| white lettering | `#FFFFFF` |
| `VI` small, `M` large | `ei` at 58% of the `x` |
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

The two SVGs are generated: `python3 scripts/icon-paths.py` outlines the letter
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
  `|dx| + |dy| <= 468 - 16`, which works out to `602 x 302` (half-diagonal
  `452`), leaving a 16-unit margin that absorbs the outline's antialiasing
- `ei` is set at 58% of the `x` and the three are tracked -0.02 em, so the run-up
  reads as one cluster against the large last letter
- the box is centered on the tile; the shear is `11°` about the baseline

The regenerated `eix-1024.png` has zero white pixels outside `|dx| + |dy| = 468`.
Below 32 px the three letters merge into the field, which is why the launcher
set starts at 16 px but the mark is designed to be read from 32 px up; vim's own
logo behaves the same way at those sizes.
