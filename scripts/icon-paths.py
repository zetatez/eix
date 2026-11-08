"""One-off generator for assets/icon/eix.svg and eix-symbolic.svg.

The mark is vim's logo in the three decisions that logo is made of: the diamond
silhouette, the green field with white lettering, and a wordmark whose letters
grow towards the last one. Vim sets `VI` small in the upper left and `M` large
in the lower right, each letter a step bigger and a step lower than the one
before, so the eye travels down the diamond to the mark's final letter. `eix`
keeps that rising order: `e` smallest, `i` next, `x` largest.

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
WORD = "eix"
# Each letter's em size, relative to the last one: the run-up climbs into the
# mark instead of sitting beside it at one size.
STEPS = (0.55, 0.72, 1.00)
# Baseline drop per letter, as a fraction of the big letter's em, so the word
# walks down the diamond's diagonal the way vim's does.
DESCENT = 0.20
SLANT_DEG = 11.0
SLANT = math.tan(math.radians(SLANT_DEG))
TRACK_EM = 0.01  # tracking, as a fraction of the big letter's em
TILE = 1024.0
# Diamond vertices, in from each edge. This is the field's size, not the
# lettering's: raising it shrinks the diamond and everything inscribed in it.
INSET = 112.0
HALF_DIAGONAL = TILE / 2 - INSET
PAD = 18.0  # clearance kept between every letter and the diamond's edge

# Vim's own colours: the logo's green field and its white lettering.
FIELD = "#019833"
INK = "#FFFFFF"

font = TTFont(FONT)
glyph_set = font.getGlyphSet()
cmap = font.getBestCmap()
assert cmap is not None, f"{FONT} has no unicode cmap"
UPEM = getattr(font["head"], "unitsPerEm", None)
assert isinstance(UPEM, int) and UPEM > 0, f"{FONT} has no unitsPerEm"
glyphs = [cmap[ord(ch)] for ch in WORD]
assert len(glyphs) == len(STEPS), "STEPS needs one entry per letter"


def transform(scale, dx, dy):
    """Shear to the right, flip to SVG's y-down, then place.

    `x' = scale*x + SLANT*scale*y`: a point higher up the glyph moves further
    right, so the letter leans right. The vertical `-scale` is not decoration --
    glyph outlines are y-up, and without it the wordmark renders upside down.
    """
    return Transform(scale, 0, SLANT * scale, -scale, dx, dy)


def layout(big):
    """Place the word, `big` being the last letter's em size in tile units.

    Returns (transforms, bbox) without centring, so the caller can measure the
    group before moving it.
    """
    track = TRACK_EM * big
    pen_x = 0.0
    transforms = []
    lo = [math.inf, math.inf]
    hi = [-math.inf, -math.inf]
    for index, (glyph, step) in enumerate(zip(glyphs, STEPS)):
        scale = big * step / UPEM
        t = transform(scale, pen_x, index * DESCENT * big)
        pen = BoundsPen(glyph_set)
        glyph_set[glyph].draw(TransformPen(pen, t))
        x0, y0, x1, y1 = pen.bounds
        lo = [min(lo[0], x0), min(lo[1], y0)]
        hi = [max(hi[0], x1), max(hi[1], y1)]
        transforms.append(t)
        pen_x += glyph_set[glyph].width * scale + track
    return transforms, lo, hi


def clearance(transforms):
    """Smallest distance from any letter to the diamond's edge.

    Measured per letter, not on the group's box: a stepped wordmark can have a
    group box that fits while one letter's corner pokes through an edge.
    """
    worst = math.inf
    for glyph, t in zip(glyphs, transforms):
        pen = BoundsPen(glyph_set)
        glyph_set[glyph].draw(TransformPen(pen, t))
        x0, y0, x1, y1 = pen.bounds
        for x in (x0, x1):
            for y in (y0, y1):
                worst = min(
                    worst, HALF_DIAGONAL - (abs(x - TILE / 2) + abs(y - TILE / 2))
                )
    return worst


def fit():
    """Largest wordmark that keeps every letter `PAD` clear of the edge.

    Each candidate is centred before it is measured: an uncentred word sits at
    the origin, which is outside the diamond at every size, so measuring there
    would reject even a one-unit mark.
    """

    def centred(big):
        _, lo, hi = layout(big)
        dx = TILE / 2 - (lo[0] + hi[0]) / 2
        dy = TILE / 2 - (lo[1] + hi[1]) / 2
        placed, _, _ = layout(big)
        return [Transform(1, 0, 0, 1, dx, dy).transform(t) for t in placed]

    low, high = 1.0, 2000.0
    for _ in range(60):
        mid = (low + high) / 2
        if clearance(centred(mid)) >= PAD:
            low = mid
        else:
            high = mid
    return low, centred(low)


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
        out.append(
            re.sub(
                r"-?\d+\.\d+",
                lambda m: f"{round(float(m.group(0)), places):g}",
                pen.getCommands(),
            )
        )
    return out


big, transforms = fit()
lo, hi = bounds(transforms)
ink_w, ink_h = hi[0] - lo[0], hi[1] - lo[1]
gap = clearance(transforms)
assert gap >= PAD - 0.5, f"a letter sits {gap:.1f} from the edge, wanted {PAD}"

DIAMOND = (
    f"M{TILE / 2:g} {INSET:g} "
    f"L{TILE - INSET:g} {TILE / 2:g} "
    f"L{TILE / 2:g} {TILE - INSET:g} "
    f"L{INSET:g} {TILE / 2:g} Z"
)
word = "".join(f'<path d="{d}"/>' for d in outline(transforms))
steps = ", ".join(f"{ch} {step:.2f}" for ch, step in zip(WORD, STEPS))

master = f"""<svg xmlns="http://www.w3.org/2000/svg" width="1024" height="1024" viewBox="0 0 1024 1024" role="img" aria-label="eix">
  <title>eix</title>
  <desc>Vim's logo lettered eix: a green diamond with a white wordmark whose
    letters grow and step down towards the last one, e small, i medium, x
    large.</desc>

  <!-- The diamond and the green are vim's own. -->
  <path d="{DIAMOND}" fill="{FIELD}"/>

  <!-- Noto Sans Bold, outlined to paths. Letter sizes relative to the x: {steps}.
       Each baseline drops {DESCENT:.2f} em, so the word walks down the diagonal, and the
       whole word leans {SLANT_DEG:.0f} degrees. Frozen at x {big:.0f} units, which keeps every
       letter {gap:.0f} clear of the edge; the wordmark is {ink_w:.0f} x {ink_h:.0f}. -->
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
    f"letters {steps} | x at {big:.0f} units | wordmark {ink_w:.0f}x{ink_h:.0f} "
    f"| clear of the edge by {gap:.0f} (pad {PAD:.0f})"
)
