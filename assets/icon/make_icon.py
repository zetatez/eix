#!/usr/bin/env python3
"""Render assets/icon/eix.svg into the launcher PNGs the packages install.

eix.svg is the vim-style green diamond with the white "eix" wordmark (recovered
from the commit that removed the old icon set). Edit the SVG and re-run:

    python3 assets/icon/make_icon.py

It writes eix.png (256x256, used by the app menu) plus png/eix-<size>.png for
every size the Makefile and the RPM spec stage. Uses rsvg-convert when present,
else ImageMagick's `magick`; no Python imaging library is needed.
"""
import shutil
import subprocess
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
SVG = HERE / "eix.svg"
SIZES = (16, 22, 24, 32, 48, 64, 128, 256, 512)


def render(size: int, out: Path) -> None:
    out.parent.mkdir(parents=True, exist_ok=True)
    if shutil.which("rsvg-convert"):
        subprocess.run(
            ["rsvg-convert", "-w", str(size), "-h", str(size),
             "--background-color=none", str(SVG), "-o", str(out)],
            check=True,
        )
    else:
        subprocess.run(
            ["magick", "-background", "none", str(SVG),
             "-resize", f"{size}x{size}", str(out)],
            check=True,
        )


def main() -> int:
    if not SVG.is_file():
        print(f"missing {SVG}", file=sys.stderr)
        return 1
    if not (shutil.which("rsvg-convert") or shutil.which("magick")):
        print("need rsvg-convert or ImageMagick `magick`", file=sys.stderr)
        return 1
    for size in SIZES:
        render(size, HERE / "png" / f"eix-{size}.png")
    shutil.copyfile(HERE / "png" / "eix-256.png", HERE / "eix.png")
    print(f"wrote eix.png and {len(SIZES)} sizes under {HERE / 'png'}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
