"""One-off generator for assets/icon/eix.svg and eix-symbolic.svg.

The mark follows vim's logo: a diamond silhouette, a green field with a white
slanted wordmark. The word is `Eix` -- the capital E carries the mark and the
`ix` run-up sits smaller on the same baseline.

Outlines Noto Sans Bold into paths, so rendering needs no font. Needs
fontTools; `scripts/icons.sh` turns the SVGs into PNG/ICNS/ICO.
"""

import math
import re

from fontTools.misc.transform import Transform
from fontTools.pens.boundsPen import BoundsPen
from fontTools.pens.svgPathPen import SVGPathPen
from fontTools.pens.transformPen import TransformPen
from fontTools.ttLib import TTFont

FONT = "/usr/share/fonts/noto/NotoSans-Bold.ttf"
WORD = "Eix"
LEAD_RATIO = 0.58  # `ix`, relative to the capital E
SLANT_DEG = 11.0
SLANT = math.tan(math.radians(SLANT_DEG))
TRACK_EM = 0.02  # tracking, as a fraction of the following letter's em
TILE = 1024.0
INSET = 44.0  # diamond vertices, in from each edge
HALF_DIAGONAL = TILE / 2 - INSET
PAD = 16.0  # field kept between the wordmark and the edge

# Vim's own colours: the logo's green field and its white lettering.
FIELD = "#019833"
INK = "#FFFFFF"

font = TTFont(FONT)
glyph_set = font.getGlyphSet()
cmap = font.getBestCmap()
assert cmap is not None, f"{FONT} has no unicode cmap"
glyphs = [cmap[ord(ch)] for ch in WORD]
UPEM = font["head"].unitsPerEm


def transform(scale, dx, dy):
    """Shear about the baseline, flip to SVG's y-down, then translate.

    Glyph outlines are y-up, so the negation on `scale` is not decoration:
    without it the wordmark is rendered upside down inside the diamond.
    """
    return Transform(scale, 0, SLANT * scale, -scale, dx, dy)


def layout(big):
    """Place the word on one baseline, `big` being the capital's em size.

    `big` is in tile units, so the glyph scale is `big / UPEM`; outlines are in
    font units. Returns (transforms, bbox) with no centring applied, so the
    caller can measure the group before moving it.
    """
    scales = [big / UPEM] + [big * LEAD_RATIO / UPEM] * (len(WORD) - 1)
    track = TRACK_EM * big
    pen_x = 0.0
    transforms = []
    lo = [math.inf, math.inf]
    hi = [-math.inf, -math.inf]
    for glyph, scale in zip(glyphs, scales):
        t = transform(scale, pen_x, 0.0)
        pen = BoundsPen(glyph_set)
        glyph_set[glyph].draw(TransformPen(pen, t))
        x0, y0, x1, y1 = pen.bounds
        lo = [min(lo[0], x0), min(lo[1], y0)]
        hi = [max(hi[0], x1), max(hi[1], y1)]
        transforms.append(t)
        pen_x += glyph_set[glyph].width * scale + track
    return transforms, lo, hi


def fit():
    """Largest wordmark whose upright box is inscribed in the diamond.

    The box corner sits at `(w/2, h/2)` from the diamond's centre, so the
    constraint is `w/2 + h/2 <= HALF_DIAGONAL - PAD`. Bisect on the capital's
    scale: a fixed growth step overshoots and puts the corner through the edge.
    """

    def half_diagonal(big):
        _, lo, hi = layout(big)
        return (hi[0] - lo[0]) / 2 + (hi[1] - lo[1]) / 2

    limit = HALF_DIAGONAL - PAD
    low, high = 1.0, 2000.0
    for _ in range(60):
        mid = (low + high) / 2
        if half_diagonal(mid) <= limit:
            low = mid
        else:
            high = mid
    big = low
    _, lo, hi = layout(big)
    dx = TILE / 2 - (lo[0] + hi[0]) / 2
    dy = TILE / 2 - (lo[1] + hi[1]) / 2
    placed, _, _ = layout(big)
    placed = [Transform(1, 0, 0, 1, dx, dy).transform(t) for t in placed]
    return big, placed


def bounds(transforms):
    lo = [math.inf, math.inf]
    hi = [-math.inf, -math.inf]
    for glyph, t in zip(glyphs, transforms):
        pen = BoundsPen(glyph_set)
        glyph_set[glyph].draw(TransformPen(pen, t))
        x0, y0, x1, y1 = pen.bounds
        lo = [min(lo[0], x0), min(lo[1], y0)]
        hi = [max(hi[0], x1), max(hi[1], y1)]
    return lo, hi


def outline(transforms, places=1):
    out = []
    for glyph, t in zip(glyphs, transforms):
        pen = SVGPathPen(glyph_set)
        glyph_set[glyph].draw(TransformPen(pen, t))
        d = pen.getCommands()
        d = re.sub(r"-?\d+\.\d+", lambda m: f"{round(float(m.group(0)), places):g}", d)
        out.append(d)
    return out


big, transforms = fit()
lo, hi = bounds(transforms)
ink_w, ink_h = hi[0] - lo[0], hi[1] - lo[1]
assert ink_w / 2 + ink_h / 2 <= HALF_DIAGONAL, "the wordmark overflows the diamond"

DIAMOND = (
    f"M{TILE / 2:g} {INSET:g} "
    f"L{TILE - INSET:g} {TILE / 2:g} "
    f"L{TILE / 2:g} {TILE - INSET:g} "
    f"L{INSET:g} {TILE / 2:g} Z"
)
word = "".join(f'<path d="{d}"/>' for d in outline(transforms))

master = f"""<svg xmlns="http://www.w3.org/2000/svg" width="1024" height="1024" viewBox="0 0 1024 1024" role="img" aria-label="eix">
  <title>eix</title>
  <desc>Vim's logo in vim's colours -- a green diamond with a slanted white
    wordmark, a capital E followed by a smaller ix on the same baseline.</desc>

  <!-- The diamond and the green are vim's own. -->
  <path d="{DIAMOND}" fill="{FIELD}"/>

  <!-- Noto Sans Bold, outlined to paths. The capital E sets the size and "ix"
       runs up to it at {LEAD_RATIO:.2f}, all three slanted {SLANT_DEG:.0f} degrees on one baseline. The
       group's box is inscribed in the diamond: {ink_w:.0f} x {ink_h:.0f}, half-diagonal
       {ink_w / 2 + ink_h / 2:.0f} of {HALF_DIAGONAL:.0f}. -->
  <g fill="{INK}">{word}
  </g>
</svg>
"""
open("assets/icon/eix.svg", "w").write(master)

# Symbolic: the wordmark alone on the 16 grid, inheriting the foreground colour.
grid = 16 / TILE
scaled = [Transform(grid, 0, 0, grid, 0, 0).transform(t) for t in transforms]
symbolic = f"""<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16" viewBox="0 0 16 16" role="img" aria-label="eix">
  <title>eix</title>
  <desc>The eix wordmark without a field, for panels, trays and symbolic icon
    themes. Inherits the foreground colour.</desc>

  <g fill="currentColor">{"".join(f'<path d="{d}"/>' for d in outline(scaled, 2))}
  </g>
</svg>
"""
open("assets/icon/eix-symbolic.svg", "w").write(symbolic)

print(
    f"capital {big:.1f} units, wordmark {ink_w:.0f}x{ink_h:.0f}, "
    f"half-diagonal {ink_w / 2 + ink_h / 2:.0f}/{HALF_DIAGONAL:.0f}"
)
