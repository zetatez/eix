# eix icon

The mark is the **vim logo in the three decisions it is made of**, lettered
`eix`: the diamond silhouette, the green field with white lettering, and a
wordmark whose letters grow towards the last one.

| Vim | eix |
| --- | --- |
| green diamond | `#019833`, vertices 112 in from each edge |
| white lettering | `#FFFFFF` |
| `VI` small, `M` large | `e` 55%, `i` 72%, `x` 100% |
| each letter steps down the diagonal | baselines drop 0.20 em per letter |
| slanted wordmark | 11° to the right |

Vim sets its leading letters small in the upper left and its final letter large
in the lower right, so the eye travels down the diamond to the mark. `eix` keeps
that rising order rather than capitalising: the direction of travel is what
reads, not the case.

The letters are Noto Sans Bold outlined to paths, so no font is needed at render
time. Every letter's box is kept clear of the diamond's edge individually: a
sheared wordmark can have a group box that fits while one letter pokes through.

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

- diamond vertices at `(512, 112)`, `(912, 512)`, `(512, 912)`, `(112, 512)`, so
  the half-diagonal is `400` and the field leaves 11% of the tile empty on each
  side -- the mark reads as a tile inside the canvas rather than the canvas
  itself
- letters are `e 0.55`, `i 0.72`, `x 1.00` of the big letter's em, and each
  baseline drops `0.20 em`, so the word walks down the diamond's diagonal
- the mark is frozen at the largest size where every letter's box stays
  `|dx| + |dy| <= 400 - 18`, an 18-unit clearance for the outline's antialiasing
  (currently `x` at 395 units, giving a `468 x 296` wordmark)
- the shear is `11°` about the baseline, and the outlines are flipped to SVG's
  y-down axis so the letters sit upright

The regenerated `eix-1024.png` has zero white pixels outside `|dx| + |dy| = 400`.
At 32 px the `x` reads and the run-up reads as two letters; at 16 px the run-up
collapses into dots, which is why the mark is drawn for 32 px and up even though
the launcher set starts at 16 px. Vim's own logo loses its wordmark at that size
too.
