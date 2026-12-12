#!/usr/bin/env python3
"""Round the corners of the README screenshots in place.

The ShareX captures are rectangles, so a few pixels of desktop show
outside the rounded corners of the tray menus and Explorer window.
Applying a rounded-rectangle alpha mask (radius matched to each
capture's window, supersampled for a smooth edge) makes those corner
triangles transparent so the images blend into the page background.
Run from anywhere; safe to re-run (already-transparent corners stay so).
"""
import sys
from pathlib import Path

from PIL import Image, ImageChops, ImageDraw

HERE = Path(__file__).parent
ASSETS = HERE / "assets"

# filename -> (inset px, corner radius px), fitted to the rounded
# corner of the window in each capture (measured from the corner
# pixels: the captures are tight to the window, so the radius is
# small — larger values shave the window's own border).
PARAMS = {
    "tray-menu.png": (0, 4),
    "tray-mounted-menu.png": (0, 4),
    "explorer-root-drive.png": (0, 7),
}


def rounded_mask(size, inset, radius):
    scale = 4
    w, h = size[0] * scale, size[1] * scale
    mask = Image.new("L", (w, h), 0)
    d = ImageDraw.Draw(mask)
    d.rounded_rectangle(
        [inset * scale, inset * scale, w - inset * scale - 1, h - inset * scale - 1],
        radius=radius * scale,
        fill=255,
    )
    return mask.resize(size, Image.LANCZOS)


def main():
    for name, (inset, radius) in PARAMS.items():
        path = ASSETS / name
        im = Image.open(path).convert("RGBA")
        mask = rounded_mask(im.size, inset, radius)
        alpha = ImageChops.multiply(im.getchannel("A"), mask)
        im.putalpha(alpha)
        im.save(path)
        print(f"rounded {path} (inset={inset}, radius={radius})")
    return 0


if __name__ == "__main__":
    sys.exit(main())
