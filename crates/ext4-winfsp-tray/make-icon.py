#!/usr/bin/env python3
"""Generate ext4-winfsp.ico (and ext4-winfsp-idle.ico) for the tray.

A hard-disk cylinder on a dark rounded tile: green for the mounted/normal
state, grey for the idle state (nothing mounted, or a volume is still being
waited for).  Pure stdlib; run from anywhere:

    python make-icon.py
"""
import struct
import sys
from pathlib import Path

HERE = Path(__file__).parent


def lerp(a, b, t):
    return tuple(int(x + (y - x) * t) for x, y in zip(a, b))


def inside_tile(px, py, size):
    """Rounded rectangle covering the whole tile, radius ~size/6."""
    r = size // 6
    x, y = px, py
    if x >= size - 1 - r and y < r:
        return (x - (size - 1 - r)) ** 2 + (y - r) ** 2 <= r * r
    if x < r and y < r:
        return (x - r) ** 2 + (y - r) ** 2 <= r * r
    if x >= size - 1 - r and y >= size - 1 - r:
        return (x - (size - 1 - r)) ** 2 + (y - (size - 1 - r)) ** 2 <= r * r
    if x < r and y >= size - 1 - r:
        return (x - r) ** 2 + (y - (size - 1 - r)) ** 2 <= r * r
    return True


def ellipse(px, py, cx, cy, rx, ry):
    return ((px - cx) / rx) ** 2 + ((py - cy) / ry) ** 2 <= 1.0


def draw(size, tile, top, body_top, body_bottom, band):
    """Return rows (top-to-bottom) of (r, g, b, a)."""
    cx = (size - 1) / 2
    left = size * 0.19
    right = size * 0.81
    rx = (right - left) / 2
    top_cy = size * 0.30
    bot_cy = size * 0.68
    ry = size * 0.13
    rows = []
    for py in range(size):
        row = []
        for px in range(size):
            if ellipse(px, py, cx, bot_cy, rx, ry):
                row.append((*body_bottom, 255))
            elif left <= px <= right and top_cy <= py <= bot_cy:
                t = (py - top_cy) / max(1.0, bot_cy - top_cy)
                near_band = any(
                    abs(py - size * f) < max(1, size // 16) for f in (0.42, 0.58)
                )
                colour = band if near_band else lerp(body_top, body_bottom, t)
                row.append((*colour, 255))
            elif ellipse(px, py, cx, top_cy, rx, ry):
                # A lighter inner ellipse suggests the top face of the disk.
                if ellipse(px, py, cx, top_cy, rx * 0.62, ry * 0.55):
                    row.append((*lerp(top, (255, 255, 255), 0.2), 255))
                else:
                    row.append((*top, 255))
            elif inside_tile(px, py, size):
                row.append((*tile, 255))
            else:
                row.append((0, 0, 0, 0))
        rows.append(row)
    return rows


def ico_image(rows, size):
    """BITMAPINFOHEADER + BGRA XOR mask (bottom-up) + 1bpp AND mask."""
    xor = bytearray()
    for row in reversed(rows):
        for r, g, b, a in row:
            xor += bytes((b, g, r, a))
    and_row = ((size + 31) // 32) * 4
    and_mask = bytes(and_row * size)
    dib = struct.pack(
        "<IiiHHIIiiII",
        40, size, size * 2, 1, 32, 0, len(xor) + len(and_mask), 0, 0, 0, 0,
    )
    return dib + bytes(xor) + and_mask


def write_ico(path, images):
    """images: list of (size, rows)."""
    header = struct.pack("<HHH", 0, 1, len(images))
    offset = len(header) + 16 * len(images)
    entries = b""
    payload = b""
    for size, rows in images:
        data = ico_image(rows, size)
        entries += struct.pack(
            "<BBBBHHII", size if size < 256 else 0, size if size < 256 else 0,
            0, 0, 1, 32, len(data), offset,
        )
        payload += data
        offset += len(data)
    path.write_bytes(header + entries + payload)
    print(f"wrote {path} ({len(header + entries + payload)} bytes)")


def main():
    green = dict(
        tile=(0x1E, 0x33, 0x24),
        top=(0x81, 0xD0, 0x74),
        body_top=(0x3E, 0x9C, 0x4F),
        body_bottom=(0x24, 0x6B, 0x33),
        band=(0x18, 0x4A, 0x24),
    )
    grey = dict(
        tile=(0x2B, 0x2B, 0x2B),
        top=(0xB8, 0xB8, 0xB8),
        body_top=(0x8A, 0x8A, 0x8A),
        body_bottom=(0x5C, 0x5C, 0x5C),
        band=(0x40, 0x40, 0x40),
    )
    for name, palette in (("ext4-winfsp.ico", green), ("ext4-winfsp-idle.ico", grey)):
        images = [(size, draw(size, **palette)) for size in (16, 32, 48)]
        write_ico(HERE / name, images)
    return 0


if __name__ == "__main__":
    sys.exit(main())
