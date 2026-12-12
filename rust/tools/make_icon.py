"""生成 rust/res/iptv.ico（托盘与窗口图标用）。

设计：圆角方块（蓝→青渐变）+ 白色播放三角。4x 超采样抗锯齿，
PNG 压缩条目打包成 ICO（Vista+，CreateIconFromResourceEx 可直接读取）。
"""

import os
import struct
import zlib

OUT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "res", "iptv.ico")
SIZES = [16, 32, 48, 64, 128, 256]


def lerp(a, b, t):
    return tuple(round(x + (y - x) * t) for x, y in zip(a, b))


def rounded_rect_contains(x, y, size, radius):
    if x < 0 or y < 0 or x > size or y > size:
        return False
    cx = min(max(x, radius), size - radius)
    cy = min(max(y, radius), size - radius)
    dx, dy = x - cx, y - cy
    return dx * dx + dy * dy <= radius * radius


def triangle_contains(x, y, size):
    # 居中播放三角（向右）
    top = size * 0.265
    bottom = size * 0.735
    left = size * 0.345
    right = size * 0.72
    if y < top or y > bottom or x < left or x > right:
        return False
    half = (bottom - top) / 2.0
    mid = (top + bottom) / 2.0
    t = (x - left) / (right - left)
    return abs(y - mid) <= half * (1.0 - t)


def draw(size):
    ss = 4
    radius = size * 0.22
    top_color = (18, 96, 250)
    bottom_color = (0, 190, 220)
    rows = []
    for py in range(size):
        row = bytearray()
        for px in range(size):
            r = g = b = a = 0.0
            for sy in range(ss):
                for sx in range(ss):
                    x = px + (sx + 0.5) / ss
                    y = py + (sy + 0.5) / ss
                    if not rounded_rect_contains(x, y, size, radius):
                        continue
                    if triangle_contains(x, y, size):
                        cr, cg, cb = (255, 255, 255)
                    else:
                        cr, cg, cb = lerp(top_color, bottom_color, y / size)
                    r += cr
                    g += cg
                    b += cb
                    a += 1.0
            n = ss * ss
            if a > 0:
                row += bytes((round(r / a), round(g / a), round(b / a), round(a / n * 255)))
            else:
                row += b"\x00\x00\x00\x00"
        rows.append(bytes(row))
    return rows


def png_bytes(size, rows):
    raw = b"".join(b"\x00" + r for r in rows)

    def chunk(tag, data):
        return (
            struct.pack(">I", len(data))
            + tag
            + data
            + struct.pack(">I", zlib.crc32(tag + data) & 0xFFFFFFFF)
        )

    return (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0))
        + chunk(b"IDAT", zlib.compress(raw, 9))
        + chunk(b"IEND", b"")
    )


def main():
    images = [(s, png_bytes(s, draw(s))) for s in SIZES]
    header = struct.pack("<HHH", 0, 1, len(images))
    offset = 6 + 16 * len(images)
    entries = b""
    for size, data in images:
        dim = 0 if size >= 256 else size
        entries += struct.pack(
            "<BBBBHHII", dim, dim, 0, 0, 1, 32, len(data), offset
        )
        offset += len(data)
    os.makedirs(os.path.dirname(OUT), exist_ok=True)
    with open(OUT, "wb") as f:
        f.write(header + entries + b"".join(d for _, d in images))
    print(f"wrote {os.path.normpath(OUT)} ({os.path.getsize(OUT)} bytes)")


if __name__ == "__main__":
    main()
