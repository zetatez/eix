# eix icon

The mark is Euler's formula, which is where the name comes from:
`e^{ix} = cos x + i·sin x`. A unit circle, the vector at angle `x`, the point it
lands on, and the angle swept from the real axis. The axis itself is the other
meaning of the name: *eix* is Catalan for "axis".

| File | Use |
| --- | --- |
| `eix.svg` | Master, 1024 grid. Launcher icons 48 px and up, docs, README. |
| `eix-small.svg` | 16-32 px variant: no angle arc, thicker ring and vector. |
| `eix-symbolic.svg` | Monochrome, `currentColor`. Panels, trays, symbolic themes. |
| `png/eix-*.png` | Rendered launcher sizes for hicolor. |
| `eix.icns` / `eix.ico` | macOS and Windows single-file bundles. |
| `preview.png` | The 512 px tile above a 16/24/32/48/64/128 px strip. |

Regenerate with `scripts/icons.sh` (`make icons`); it needs `rsvg-convert`,
`python3`, and ImageMagick for the `.ico`.

## Palette

Every color is taken from the `dark-eix` TUI preset so the icon and the app read
as one product.

| Role | Color | Contrast on tile |
| --- | --- | --- |
| Tile | `#232a2b` → `#141819` | 14.6:1 against a white desktop |
| Circle (ink) | `#d8dad8` | 12.0:1 |
| Vector (string) | `#80b979` | 7.3:1 |
| Endpoint (string) | `#80b979` | 7.3:1 |
| Angle (function) | `#1e66f5` | 3.4:1 |
| Origin (error) | `#ec5f66` | 5.1:1 |

## Geometry

On the 1024 grid, centered at `(512, 512)`:

- circle radius `292`, stroke `72`
- vector to `(691.8, 281.9)`, i.e. radius `292` at `52°` above the real axis
- angle arc radius `196`, from the real axis to the vector
- endpoint radius `46`, origin radius `38`

At 16 px the small source keeps only the circle, the vector, the endpoint and
the origin, at a `8.2` radius inside a 32 grid. The full mark's arc and 2 px
ring turn to grey mush below about 48 px, so the small variant is a separate
drawing rather than a scaled copy.
