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


def draw(size, ss=8):
    """Draw at ss x resolution, then downsample so every edge is antialiased."""
    from PIL import ImageDraw
    n = size * ss
    img = Image.new("RGBA", (n, n), (0, 0, 0, 0))
    d = ImageDraw.Draw(img)
    cx = cy = n / 2.0
    r = n * 0.48

    def ell(x, y, rx, ry, fill):
        d.ellipse([cx + (x - rx) * r, cy + (y - ry) * r,
                   cx + (x + rx) * r, cy + (y + ry) * r], fill=fill)

    ell(0, 0, 1, 1, WHITE)
    ell(0, 0, 0.86, 0.86, GREEN)
    ell(-0.24, 0.55, 0.17, 0.09, ORANGE)  # feet
    ell(0.24, 0.55, 0.17, 0.09, ORANGE)
    ell(0, 0.03, 0.47, 0.61, BLACK)       # body
    ell(0, 0.20, 0.27, 0.40, WHITE)       # belly
    for s in (-1, 1):
        ell(s * 0.17, -0.24, 0.10, 0.14, WHITE)  # eyes
        if size * 0.48 >= 14.0:
            ell(s * 0.17, -0.22, 0.05, 0.08, BLACK)  # pupils
    d.polygon([(cx - 0.15 * r, cy - 0.14 * r), (cx + 0.15 * r, cy - 0.14 * r),
               (cx, cy + 0.03 * r)], fill=ORANGE)  # beak
    return img.resize((size, size), Image.LANCZOS)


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
