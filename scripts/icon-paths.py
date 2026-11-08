"""One-off generator for assets/icon/eix.svg and eix-symbolic.svg.

Outlines the lowercase "e" of Noto Sans Bold into a path, shears it 11
degrees, and inscribes its bounding box in the vim-style diamond. Needs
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
SLANT_DEG = 11.0
SLANT = math.tan(math.radians(SLANT_DEG))
TILE = 1024.0
INSET = 44.0
HALF_DIAGONAL = TILE / 2 - INSET
# Breathing room between the letter's inscribed box and the diamond's edge.
# 14 leaves a clear field at 16 px and still absorbs the antialiasing bleed of
# the outline at 1024 (a 10-unit margin let a few edge pixels land 3 units out).
PAD = 14.0

font = TTFont(FONT)
glyphs = font.getGlyphSet()
cmap = font.getBestCmap()
assert cmap is not None, f"{FONT} has no unicode cmap"
glyph = cmap[ord("e")]


def transform(scale, dx, dy):
    # Shear around the baseline, then place: x' = x + SLANT * y.
    return Transform(scale, 0, -SLANT * scale, scale, dx + SLANT * scale * dy, dy)


def bounds(scale, dx, dy):
    pen = BoundsPen(glyphs)
    glyphs[glyph].draw(TransformPen(pen, transform(scale, dx, dy)))
    return pen.bounds


def path(scale, dx, dy):
    pen = SVGPathPen(glyphs)
    glyphs[glyph].draw(TransformPen(pen, transform(scale, dx, dy)))
    return pen.getCommands()


def fit(margin):
    """Largest upright-box fit inside |dx| + |dy| <= HALF_DIAGONAL."""
    x0, y0, x1, y1 = bounds(1.0, 0.0, 0.0)
    aspect = (y1 - y0) / (x1 - x0)
    width = 2 * (HALF_DIAGONAL - margin) / (1 + aspect)
    scale = width / (x1 - x0)
    x0, y0, x1, y1 = bounds(scale, 0.0, 0.0)
    dx = TILE / 2 - (x0 + x1) / 2
    dy = TILE / 2 - (y0 + y1) / 2
    return scale, dx, dy, bounds(scale, dx, dy)


def round_path(d, places=1):
    return re.sub(r"-?\d+\.\d+", lambda m: f"{round(float(m.group(0)), places):g}", d)


scale, dx, dy, (x0, y0, x1, y1) = fit(PAD)
ink_w, ink_h = x1 - x0, y1 - y0
assert ink_w / 2 + ink_h / 2 <= HALF_DIAGONAL, "the letter overflows the diamond"
print(
    f"ink {ink_w:.0f}x{ink_h:.0f}, half-diagonal {ink_w / 2 + ink_h / 2:.0f}"
    f"/{HALF_DIAGONAL:.0f}, scale {scale:.4f}"
)

DIAMOND = f"M{TILE / 2:g} {INSET:g} L{TILE - INSET:g} {TILE / 2:g} L{TILE / 2:g} {TILE - INSET:g} L{INSET:g} {TILE / 2:g} Z"
FIELD = "#80b979"
INK = "#171b1c"

master = f"""<svg xmlns="http://www.w3.org/2000/svg" width="1024" height="1024" viewBox="0 0 1024 1024" role="img" aria-label="eix">
  <title>eix</title>
  <desc>A lowercase e on a green diamond, drawn the way the vim mark is: one flat
    field, one ink letter, no gradient or rim. The e is the initial of eix and
    Euler's number.</desc>

  <!-- The vim silhouette: a diamond, which keeps a wide field at 16 px where a
       rounded square loses its corners to antialiasing. -->
  <path d="{DIAMOND}" fill="{FIELD}"/>

  <!-- Noto Sans Bold, outlined to a path and sheared {SLANT_DEG:.0f} degrees so the letter leans
       with the diamond. The bounding box is inscribed: {ink_w:.0f} x {ink_h:.0f}, half-diagonal
       {ink_w / 2 + ink_h / 2:.0f} of {HALF_DIAGONAL:.0f}, so the counters stay inside the field. -->
  <path fill="{INK}" d="{round_path(path(scale, dx, dy))}"/>
</svg>
"""
open("assets/icon/eix.svg", "w").write(master)

# Symbolic variant: the same letter on the 16 grid, no field, inherits colour.
grid = 16 / TILE
symbolic = f"""<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16" viewBox="0 0 16 16" role="img" aria-label="eix">
  <title>eix</title>
  <desc>The e without a field, for panels, trays and symbolic icon themes.
    Inherits the foreground colour.</desc>

  <path fill="currentColor" d="{round_path(path(scale * grid, dx * grid, dy * grid), 2)}"/>
</svg>
"""
open("assets/icon/eix-symbolic.svg", "w").write(symbolic)
