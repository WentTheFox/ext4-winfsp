#!/usr/bin/env python3
"""Generate the site icon: the green drive badge on its own.

This is the same disc drawn by composite_badge() in
crates/ext4-winfsp/src/main.rs for Explorer drive icons (green disc,
white ring, simple penguin: black body, white belly, orange beak and
feet), centred on a transparent canvas instead of a disc corner.
Writes docs/favicon.ico (16/32/48/256) and
docs/assets/ext4-winfsp-badge.png (512). Run from anywhere.
"""
import sys
from pathlib import Path

from PIL import Image

HERE = Path(__file__).parent
GREEN = (0x2E, 0x9E, 0x4F)
WHITE = (255, 255, 255)
BLACK = (0x11, 0x18, 0x27)
ORANGE = (0xF9, 0x73, 0x16)


def in_ellipse(px, py, cx, cy, rx, ry):
    return ((px - cx) / rx) ** 2 + ((py - cy) / ry) ** 2 <= 1.0


def _sign(px, py, x1, y1, x2, y2):
    return (px - x2) * (y1 - y2) - (x1 - x2) * (py - y2)


def in_triangle(px, py, a, b, c):
    d1 = _sign(px, py, *a, *b)
    d2 = _sign(px, py, *b, *c)
    d3 = _sign(px, py, *c, *a)
    return not (((d1 < 0) or (d2 < 0) or (d3 < 0)) and ((d1 > 0) or (d2 > 0) or (d3 > 0)))


def draw(size):
    img = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    px = img.load()
    cx = cy = size / 2.0
    r = size * 0.48
    for y in range(size):
        for x in range(size):
            fx, fy = x + 0.5, y + 0.5
            d = ((fx - cx) ** 2 + (fy - cy) ** 2) ** 0.5
            if d > r:
                continue
            color = WHITE if d > r * 0.86 else GREEN
            if in_ellipse(fx, fy, cx - 0.24 * r, cy + 0.55 * r, 0.17 * r, 0.09 * r) or \
               in_ellipse(fx, fy, cx + 0.24 * r, cy + 0.55 * r, 0.17 * r, 0.09 * r):
                color = ORANGE  # feet
            if in_ellipse(fx, fy, cx, cy + 0.03 * r, 0.47 * r, 0.61 * r):
                color = BLACK  # body
            if in_ellipse(fx, fy, cx, cy + 0.20 * r, 0.27 * r, 0.40 * r):
                color = WHITE  # belly
            if in_ellipse(fx, fy, cx - 0.17 * r, cy - 0.24 * r, 0.10 * r, 0.14 * r) or \
               in_ellipse(fx, fy, cx + 0.17 * r, cy - 0.24 * r, 0.10 * r, 0.14 * r):
                color = WHITE  # eyes
            if r >= 14.0:
                if in_ellipse(fx, fy, cx - 0.17 * r, cy - 0.22 * r, 0.05 * r, 0.08 * r) or \
                   in_ellipse(fx, fy, cx + 0.17 * r, cy - 0.22 * r, 0.05 * r, 0.08 * r):
                    color = BLACK  # pupils
            if in_triangle(fx, fy,
                           (cx - 0.15 * r, cy - 0.14 * r),
                           (cx + 0.15 * r, cy - 0.14 * r),
                           (cx, cy + 0.03 * r)):
                color = ORANGE  # beak
            if d > r - 1.0:
                t = min(1.0, max(0.0, (r - d) + 0.5))
                px[x, y] = (*color, round(255 * t))
            else:
                px[x, y] = (*color, 255)
    return img


def main():
    base = draw(256)
    base.save(HERE / "favicon.ico",
              format="ICO", sizes=[(16, 16), (32, 32), (48, 48), (256, 256)])
    print(f"wrote {HERE / 'favicon.ico'}")
    png = draw(512)
    png.save(HERE / "assets" / "ext4-winfsp-badge.png")
    print(f"wrote {HERE / 'assets' / 'ext4-winfsp-badge.png'}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
