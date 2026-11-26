#!/usr/bin/env python3
"""Build `eix.ico` from the PNG set next to it.

An ICO is a tiny directory followed by the images. Windows accepts PNG-
compressed entries, so the sizes this repo already ships can be copied in
verbatim: no ImageMagick, no re-encoding. A missing size is resized from the
256px master when Pillow is available; without Pillow the script refuses rather
than writing a shorter icon.
"""

from __future__ import annotations

import struct
import sys
from pathlib import Path

SIZES = (16, 32, 48, 256)
HERE = Path(__file__).resolve().parent
PNG_DIR = HERE / "png"
OUT = HERE / "eix.ico"


def read_png(size: int) -> bytes:
    """The PNG bytes for one size, resized from 256 only when pillowed."""
    path = PNG_DIR / f"eix-{size}.png"
    if path.exists():
        return path.read_bytes()
    master = PNG_DIR / "eix-256.png"
    if not master.exists():
        raise SystemExit(f"missing {master}; run make_icon.py first")
    try:
        from PIL import Image  # type: ignore[import-not-found]
    except ImportError:
        raise SystemExit(
            f"missing {path} and Pillow is unavailable to resize {master.name}"
        ) from None
    import io

    with Image.open(master) as image:
        resized = image.convert("RGBA").resize((size, size), Image.LANCZOS)
        buffer = io.BytesIO()
        resized.save(buffer, format="PNG", optimize=True)
        return buffer.getvalue()


def build() -> bytes:
    images = [(size, read_png(size)) for size in SIZES]
    # ICONDIR: reserved=0, type=1 (icon), count.
    header = struct.pack("<HHH", 0, 1, len(images))
    offset = 6 + 16 * len(images)
    entries = bytearray()
    payload = bytearray()
    for size, data in images:
        # 0 means 256 in the directory byte.
        dimension = 0 if size >= 256 else size
        entries += struct.pack(
            "<BBBBHHII",
            dimension,  # width
            dimension,  # height
            0,  # palette colours
            0,  # reserved
            1,  # colour planes
            32,  # bits per pixel
            len(data),
            offset,
        )
        payload += data
        offset += len(data)
    return bytes(header) + bytes(entries) + bytes(payload)


def main() -> int:
    data = build()
    OUT.write_bytes(data)
    print(f"wrote {OUT} ({len(data)} bytes, sizes {', '.join(map(str, SIZES))})")
    return 0


if __name__ == "__main__":
    sys.exit(main())
