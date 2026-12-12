#!/usr/bin/env python3
"""生成多尺寸应用图标（ICO，BMP 条目）。

用法：
    python3 tools/gen_icon.py assets/app.ico                    # 窗口/程序图标（16–256）
    python3 tools/gen_icon.py assets/app-tray.ico tray          # 托盘图标（16–32）

无第三方依赖：自带超采样光栅化与 ICO/BMP 编码。
注意：`image` crate 只开了 `ico` feature，PNG 压缩条目解不出来，所以必须用 BMP 条目。
"""
import math
import struct
import sys

SIZES = [16, 24, 32, 48, 64, 128, 256]

C1 = (99, 102, 241)    # indigo-500
C2 = (6, 182, 212)     # cyan-500
WHITE = (255, 255, 255)

MARGIN = 0.035
RADIUS = 0.215
STROKE = 0.100
CHEVRON = [(0.30, 0.34), (0.515, 0.50), (0.30, 0.66)]
UNDERSCORE = [(0.565, 0.66), (0.735, 0.66)]

# 小尺寸更粗、更大，避免 16px 下糊成一团
CHEVRON_SMALL = [(0.30, 0.30), (0.55, 0.50), (0.30, 0.70)]
UNDERSCORE_SMALL = [(0.60, 0.70), (0.755, 0.70)]


def params_for(size):
    if size <= 24:
        return 0.155, CHEVRON_SMALL, UNDERSCORE_SMALL
    if size <= 48:
        return 0.125, CHEVRON_SMALL, UNDERSCORE
    return STROKE, CHEVRON, UNDERSCORE


def inside_round_rect(px, py, x0, y0, x1, y1, r):
    if px < x0 or px > x1 or py < y0 or py > y1:
        return False
    cx = min(max(px, x0 + r), x1 - r)
    cy = min(max(py, y0 + r), y1 - r)
    dx, dy = px - cx, py - cy
    return dx * dx + dy * dy <= r * r


def seg_dist(px, py, ax, ay, bx, by):
    vx, vy = bx - ax, by - ay
    wx, wy = px - ax, py - ay
    denom = vx * vx + vy * vy
    t = 0.0 if denom == 0 else max(0.0, min(1.0, (wx * vx + wy * vy) / denom))
    dx, dy = wx - t * vx, wy - t * vy
    return math.sqrt(dx * dx + dy * dy)


def render(size, ss=8):
    stroke, chevron, underscore = params_for(size)
    n = size * ss
    x0, y0 = MARGIN * n, MARGIN * n
    x1, y1 = n - MARGIN * n, n - MARGIN * n
    r = RADIUS * n
    half = stroke * n / 2.0
    pts = [((x * n), (y * n)) for x, y in chevron]
    under = [(x * n, y * n) for x, y in underscore]

    acc = [[[0.0, 0.0, 0.0, 0.0] for _ in range(size)] for _ in range(size)]
    for yy in range(n):
        py = yy + 0.5
        for xx in range(n):
            px = xx + 0.5
            if not inside_round_rect(px, py, x0, y0, x1, y1, r):
                continue
            t = (px / n + py / n) / 2.0
            base = [C1[i] + (C2[i] - C1[i]) * t for i in range(3)]
            glyph = False
            for a, b in zip(pts, pts[1:]):
                if seg_dist(px, py, a[0], a[1], b[0], b[1]) <= half:
                    glyph = True
                    break
            if not glyph:
                if seg_dist(px, py, under[0][0], under[0][1], under[1][0], under[1][1]) <= half:
                    glyph = True
            cell = acc[yy // ss][xx // ss]
            if glyph:
                for i in range(3):
                    cell[i] += WHITE[i]
            else:
                for i in range(3):
                    cell[i] += base[i]
            cell[3] += 255.0

    scale = float(ss * ss)
    rows = []
    for y in range(size):
        row = bytearray()
        for x in range(size):
            r_, g_, b_, a_ = acc[y][x]
            a = int(round(min(255.0, a_ / scale)))
            if a == 0:
                row += b"\x00\x00\x00\x00"
            else:
                rr = int(round(min(255.0, r_ / scale)))
                gg = int(round(min(255.0, g_ / scale)))
                bb = int(round(min(255.0, b_ / scale)))
                row += bytes((bb, gg, rr, a))
        rows.append(row)
    return rows


def dib_entry(size, rows):
    header = struct.pack(
        "<IiiHHIIiiII",
        40, size, size * 2, 1, 32, 0, size * size * 4, 0, 0, 0, 0,
    )
    body = bytearray(header)
    for row in reversed(rows):          # bottom-up
        body += row
    mask_row = ((size + 31) // 32) * 4
    body += b"\x00" * (mask_row * size)
    return bytes(body)


def png_bytes(size, rows):
    import zlib
    raw = bytearray()
    for row in rows:
        raw.append(0)
        raw += row
    def chunk(tag, data):
        c = struct.pack(">I", len(data)) + tag + data
        return c + struct.pack(">I", zlib.crc32(tag + data) & 0xFFFFFFFF)
    ihdr = struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0)
    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", ihdr)
            + chunk(b"IDAT", zlib.compress(bytes(raw), 9)) + chunk(b"IEND", b""))


ICONSET_SLOTS = {
    "icon_16x16.png": 16,
    "icon_32x32.png": 32,
    "icon_128x128.png": 128,
    "icon_256x256.png": 256,
}


def bgra_rows_to_rgba(rows):
    """render() 产出的是 BMP 用的 BGRA；PNG 必须是 RGBA，否则红蓝互换。"""
    out = []
    for row in rows:
        rgba = bytearray(len(row))
        for i in range(0, len(row), 4):
            b, g, r, a = row[i], row[i + 1], row[i + 2], row[i + 3]
            rgba[i], rgba[i + 1], rgba[i + 2], rgba[i + 3] = r, g, b, a
        out.append(rgba)
    return out


def write_iconset(out_dir):
    """输出 macOS .iconset（16/32/128/256 直接渲染，512/1024 由 256 放大）。

    之后用 `iconutil -c icns <out_dir>` 生成 .icns。
    """
    import os
    os.makedirs(out_dir, exist_ok=True)
    for name, size in ICONSET_SLOTS.items():
        rows = bgra_rows_to_rgba(render(size, 8 if size <= 48 else 4))
        open(os.path.join(out_dir, name), "wb").write(png_bytes(size, rows))
    # @2x 槽位
    for name, size in (("icon_16x16@2x.png", 32), ("icon_32x32@2x.png", 64),
                       ("icon_128x128@2x.png", 256), ("icon_256x256@2x.png", 512)):
        rows = bgra_rows_to_rgba(render(size, 8 if size <= 48 else 4))
        open(os.path.join(out_dir, name), "wb").write(png_bytes(size, rows))
    # 512/1024 用 256 放大，避免纯 Python 渲染 4096² 采样
    big = png_bytes(256, bgra_rows_to_rgba(render(256, 4)))
    open(os.path.join(out_dir, "_src256.png"), "wb").write(big)
    print(f"wrote {out_dir}")


def main(out_ico, out_preview=None, sizes=None):
    sizes = sizes or SIZES
    payloads = []
    for size in sizes:
        ss = 8 if size <= 48 else 4
        rows = render(size, ss)
        payloads.append((size, dib_entry(size, rows)))
        if out_preview and size == 256:
            open(out_preview, "wb").write(png_bytes(size, rows))

    count = len(payloads)
    header = struct.pack("<HHH", 0, 1, count)
    offset = 6 + 16 * count
    entries = b""
    data = b""
    for size, payload in payloads:
        w = 0 if size >= 256 else size
        entries += struct.pack("<BBBBHHII", w, w, 0, 0, 1, 32, len(payload), offset)
        offset += len(payload)
        data += payload
    open(out_ico, "wb").write(header + entries + data)
    print(f"wrote {out_ico}: {count} entries ({', '.join(str(s) for s in sizes)})")


if __name__ == "__main__":
    if len(sys.argv) > 2 and sys.argv[2] == "iconset":
        write_iconset(sys.argv[1])
    elif len(sys.argv) > 2 and sys.argv[2] == "tray":
        main(sys.argv[1], None, [16, 20, 24, 32])
    else:
        main(sys.argv[1], None)
