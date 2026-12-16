#!/usr/bin/env python3
"""Generate ext4-winfsp.ico (and ext4-winfsp-idle.ico) for the tray / installer.

The penguin-on-a-disc mark, identical to the Explorer drive badge and the
website favicon, drawn antialiased (8x supersampling): green disc with a white ring for the
mounted/normal state, a desaturated grey one for the idle state.  Sizes
16/24/32/48 are BMP entries (what the tray loader reads); 256 is PNG for
shortcuts and Explorer.  Needs Pillow; run from anywhere:

    python make-icon.py
"""
import io
import struct
import sys
from pathlib import Path

from PIL import Image, ImageDraw

HERE = Path(__file__).parent
SS = 8  # supersampling factor

GREEN = dict(
    disc=(0x2E, 0x9E, 0x4F), ring=(255, 255, 255),
    body=(0x11, 0x18, 0x27), belly=(255, 255, 255), beak=(0xF9, 0x73, 0x16),
)
GREY = dict(
    disc=(0x8A, 0x8A, 0x8A), ring=(0xE6, 0xE6, 0xE6),
    body=(0x2B, 0x2B, 0x2B), belly=(0xF2, 0xF2, 0xF2), beak=(0xB0, 0xB0, 0xB0),
)


def render(size, c):
    """Same geometry as composite_badge() in crates/ext4-winfsp/src/main.rs and
    docs/make-badge-icon.py, so every icon in the project is the same mark."""
    n = size * SS
    img = Image.new("RGBA", (n, n), (0, 0, 0, 0))
    d = ImageDraw.Draw(img)
    cx = cy = n / 2
    r = n * 0.48

    def ell(x, y, rx, ry, fill):
        d.ellipse([cx + (x - rx) * r, cy + (y - ry) * r,
                   cx + (x + rx) * r, cy + (y + ry) * r], fill=fill)

    ell(0, 0, 1, 1, c["ring"])
    ell(0, 0, 0.86, 0.86, c["disc"])
    ell(-0.24, 0.55, 0.17, 0.09, c["beak"])    # feet
    ell(0.24, 0.55, 0.17, 0.09, c["beak"])
    ell(0, 0.03, 0.47, 0.61, c["body"])        # body
    ell(0, 0.20, 0.27, 0.40, c["belly"])       # belly
    for s in (-1, 1):                          # eyes
        ell(s * 0.17, -0.24, 0.10, 0.14, c["belly"])
        if size * 0.48 >= 14.0:
            ell(s * 0.17, -0.22, 0.05, 0.08, c["body"])
    d.polygon([(cx - 0.15 * r, cy - 0.14 * r), (cx + 0.15 * r, cy - 0.14 * r),
               (cx, cy + 0.03 * r)], fill=c["beak"])  # beak
    return img.resize((size, size), Image.LANCZOS)


def bmp_entry(img):
    size = img.width
    px = img.load()
    xor = bytearray()
    for y in range(size - 1, -1, -1):
        for x in range(size):
            r, g, b, a = px[x, y]
            xor += bytes((b, g, r, a))
    and_mask = bytes(((size + 31) // 32) * 4 * size)
    dib = struct.pack("<IiiHHIIiiII", 40, size, size * 2, 1, 32, 0,
                      len(xor) + len(and_mask), 0, 0, 0, 0)
    return dib + bytes(xor) + and_mask


def png_entry(img):
    buf = io.BytesIO()
    img.save(buf, format="PNG", optimize=True)
    return buf.getvalue()


def write_ico(path, palette):
    entries = []
    for size in (16, 24, 32, 48):
        entries.append((size, bmp_entry(render(size, palette))))
    entries.append((256, png_entry(render(256, palette))))
    header = struct.pack("<HHH", 0, 1, len(entries))
    offset = len(header) + 16 * len(entries)
    table = payload = b""
    for size, data in entries:
        table += struct.pack("<BBBBHHII", size % 256, size % 256, 0, 0, 1, 32,
                             len(data), offset)
        payload += data
        offset += len(data)
    path.write_bytes(header + table + payload)
    print(f"wrote {path} ({len(header + table + payload)} bytes)")


def main():
    write_ico(HERE / "ext4-winfsp.ico", GREEN)
    write_ico(HERE / "ext4-winfsp-idle.ico", GREY)
    return 0


if __name__ == "__main__":
    sys.exit(main())
