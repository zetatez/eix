#!/bin/sh
# Regenerate the launcher icon assets from the two SVG sources.
#
# Usage: scripts/icons.sh
#
# Requires rsvg-convert, python3 for the ICNS container, and ImageMagick for
# eix.ico. Linux packages install the PNGs and the SVG; eix.icns and eix.ico
# are for macOS and Windows shells that want a single file.

set -eu

cd "$(dirname "$0")/.."

SRC=assets/icon/eix.svg
OUT=assets/icon

command -v rsvg-convert >/dev/null 2>&1 || {
	printf 'rsvg-convert is required (librsvg)\n' >&2
	exit 1
}

mkdir -p "$OUT/png"

# One source for every size: the mark is a single flat shape, so there is no
# small-size redraw to keep in sync.
for size in 16 22 24 32 48 64 128 256 512 1024; do
	rsvg-convert -w "$size" -h "$size" "$SRC" -o "$OUT/png/eix-$size.png"
done

# ICNS holds PNG data in typed chunks. icp4-icp6 carry the 16/32/64 px
# non-retina sizes for pre-Big Sur macOS; ic11-ic14 are the @2x retina slots,
# so their pixel sizes are the doubled variants of the 16/32/128/256 pt sizes.
python3 - <<'PY'
import struct
from pathlib import Path

out = Path("assets/icon")
chunks = [
    ("icp4", 16), ("icp5", 32), ("icp6", 64),
    ("ic07", 128), ("ic08", 256), ("ic09", 512), ("ic10", 1024),
    ("ic11", 32), ("ic12", 64), ("ic13", 256), ("ic14", 512),
]
body = b"".join(
    kind.encode() + struct.pack(">I", len(png) + 8) + png
    for kind, size in chunks
    for png in [(out / "png" / f"eix-{size}.png").read_bytes()]
)
(out / "eix.icns").write_bytes(b"icns" + struct.pack(">I", len(body) + 8) + body)
PY

if command -v magick >/dev/null 2>&1; then
	magick "$OUT/png/eix-16.png" "$OUT/png/eix-24.png" "$OUT/png/eix-32.png" \
		"$OUT/png/eix-48.png" "$OUT/png/eix-64.png" "$OUT/png/eix-128.png" \
		"$OUT/png/eix-256.png" \
		-define icon:auto-resize=256,128,64,48,32,24,16 "$OUT/eix.ico"
	# Preview sheet: the 512 px tile above a strip of the small sizes, so a
	# reviewer can see whether the mark survives at 16 px.
	magick "$OUT/png/eix-512.png" -background '#f4f4f2' -flatten "$OUT/.big.png"
	magick montage "$OUT/png/eix-16.png" "$OUT/png/eix-24.png" "$OUT/png/eix-32.png" \
		"$OUT/png/eix-48.png" "$OUT/png/eix-64.png" "$OUT/png/eix-128.png" \
		-background '#f4f4f2' -geometry +14+14 -tile 6x1 "$OUT/.strip.png"
	magick "$OUT/.big.png" "$OUT/.strip.png" -background '#f4f4f2' -gravity center \
		-append -bordercolor '#f4f4f2' -border 18 -strip "$OUT/preview.png"
	rm -f "$OUT/.big.png" "$OUT/.strip.png"
fi

printf 'wrote %s/png, %s/eix.icns, %s/eix.ico, %s/preview.png\n' "$OUT" "$OUT" "$OUT" "$OUT"
