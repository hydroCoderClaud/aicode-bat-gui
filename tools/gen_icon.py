#!/usr/bin/env python3
"""生成多尺寸应用图标（ICO，BMP 条目）。

用法：
    python3 tools/gen_icon.py assets/app.ico                    # 窗口/程序图标（16–256）
    python3 tools/gen_icon.py assets/app-tray.ico tray          # 托盘图标（16–32）
    python3 tools/gen_icon.py /tmp/AppIcon.iconset iconset      # macOS .iconset

无第三方依赖：自带超采样光栅化与 ICO/BMP/PNG 编码。
注意：`image` crate 只开了 `ico` feature，PNG 压缩条目解不出来，所以 ICO 里必须用 BMP 条目。
"""
import math
import os
import struct
import sys

SIZES = [16, 24, 32, 48, 64, 128, 256]

C1 = (99, 102, 241)    # indigo-500
C2 = (6, 182, 212)     # cyan-500
WHITE = (255, 255, 255)

MARGIN = 0.035
RADIUS = 0.215

# 字标：大 Z（左上）+ 右下白色圆形徽章，徽章里镂空 "AI"。
# 线段 = (x1, y1, x2, y2, 线宽)，坐标 0..1。
Z_BADGE = [
    (0.185, 0.230, 0.610, 0.230, 0.100),
    (0.610, 0.230, 0.185, 0.590, 0.100),
    (0.185, 0.590, 0.610, 0.590, 0.100),
]
AI_CUTOUT = [
    (0.648, 0.800, 0.698, 0.664, 0.022),   # A 左腿
    (0.698, 0.664, 0.748, 0.800, 0.022),   # A 右腿
    (0.666, 0.758, 0.730, 0.758, 0.022),   # A 横
    (0.782, 0.664, 0.782, 0.800, 0.022),   # I
]
BADGE = (0.705, 0.700, 0.215)

# 16px：简化 AI 字形，尽量让任务栏小图标仍能辨认徽章。
AI_TINY = [
    (0.650, 0.825, 0.700, 0.675, 0.045),  # A 左腿
    (0.700, 0.675, 0.750, 0.825, 0.045),  # A 右腿
    (0.670, 0.775, 0.730, 0.775, 0.040),  # A 横
    (0.805, 0.675, 0.805, 0.825, 0.045),  # I
]
BADGE_TINY = (0.755, 0.755, 0.225)

# 24–32px：保留简洁 Z 与 AI 徽章，供任务栏和标题栏使用。
Z_MEDIUM = [
    (0.175, 0.250, 0.575, 0.250, 0.115),
    (0.575, 0.250, 0.175, 0.620, 0.115),
    (0.175, 0.620, 0.575, 0.620, 0.115),
]
BADGE_MEDIUM = (0.720, 0.720, 0.195)

# ≤16px：加粗 Z，配合简化 AI 徽章。
Z_SMALL = [
    (0.255, 0.275, 0.745, 0.275, 0.140),
    (0.745, 0.275, 0.255, 0.725, 0.140),
    (0.255, 0.725, 0.745, 0.725, 0.140),
]


def params_for(size):
    """返回 (白色线段, 徽章内镂空线段, 白色圆)"""
    if size <= 16:
        return Z_SMALL, AI_TINY, BADGE_TINY
    if size <= 32:
        return Z_SMALL, AI_CUTOUT, BADGE_MEDIUM
    if size <= 64:
        return Z_MEDIUM, AI_CUTOUT, BADGE_MEDIUM
    return Z_BADGE, AI_CUTOUT, BADGE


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
    segs, cut, circle = params_for(size)
    n = size * ss
    x0, y0 = MARGIN * n, MARGIN * n
    x1, y1 = n - MARGIN * n, n - MARGIN * n
    r = RADIUS * n
    white_segs = [(a * n, b * n, c * n, d * n, w * n / 2.0) for a, b, c, d, w in segs]
    cut_segs = [(a * n, b * n, c * n, d * n, w * n / 2.0) for a, b, c, d, w in cut]
    circ = (circle[0] * n, circle[1] * n, circle[2] * n) if circle else None

    acc = [[[0.0, 0.0, 0.0, 0.0] for _ in range(size)] for _ in range(size)]
    for yy in range(n):
        py = yy + 0.5
        for xx in range(n):
            px = xx + 0.5
            if not inside_round_rect(px, py, x0, y0, x1, y1, r):
                continue
            t = (px / n + py / n) / 2.0
            base = [C1[i] + (C2[i] - C1[i]) * t for i in range(3)]
            in_circle = (
                circ is not None
                and (px - circ[0]) ** 2 + (py - circ[1]) ** 2 <= circ[2] ** 2
            )
            on_white = any(
                seg_dist(px, py, a, b, c, d) <= h for a, b, c, d, h in white_segs
            )
            if in_circle:
                cut_out = any(
                    seg_dist(px, py, a, b, c, d) <= h for a, b, c, d, h in cut_segs
                )
                on_white = not cut_out
            cell = acc[yy // ss][xx // ss]
            col = WHITE if on_white else base
            for i in range(3):
                cell[i] += col[i]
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
                row += bytes((
                    int(round(min(255.0, b_ / scale))),
                    int(round(min(255.0, g_ / scale))),
                    int(round(min(255.0, r_ / scale))),
                    a,
                ))
        rows.append(row)
    return rows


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
        return (struct.pack(">I", len(data)) + tag + data
                + struct.pack(">I", zlib.crc32(tag + data) & 0xFFFFFFFF))

    ihdr = struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0)
    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", ihdr)
            + chunk(b"IDAT", zlib.compress(bytes(raw), 9)) + chunk(b"IEND", b""))


ICONSET = [
    ("icon_16x16.png", 16, 8),
    ("icon_16x16@2x.png", 32, 8),
    ("icon_32x32.png", 32, 8),
    ("icon_32x32@2x.png", 64, 8),
    ("icon_128x128.png", 128, 4),
    ("icon_128x128@2x.png", 256, 4),
    ("icon_256x256.png", 256, 4),
    ("icon_256x256@2x.png", 512, 2),
    ("icon_512x512.png", 512, 2),
    ("icon_512x512@2x.png", 1024, None),   # 由 512 最近邻放大（4096² 采样太慢）
]


def upscale2(rows, size):
    """2x 双线性放大（预乘 alpha，避免半透明边缘发黑）。"""
    src = size // 2
    big = [[0] * (src * 4) for _ in range(src)]
    for y in range(src):
        row = rows[y]
        for x in range(src):
            big[y][x * 4:x * 4 + 4] = row[x * 4:x * 4 + 4]

    out = []
    for y in range(size):
        sy = min(max((y - 0.5) / 2.0, 0.0), src - 1)
        y0 = int(sy)
        y1 = min(y0 + 1, src - 1)
        fy = sy - y0
        row_out = bytearray()
        r0, r1 = big[y0], big[y1]
        for x in range(size):
            sx = min(max((x - 0.5) / 2.0, 0.0), src - 1)
            x0 = int(sx)
            x1 = min(x0 + 1, src - 1)
            fx = sx - x0
            acc = [0.0, 0.0, 0.0, 0.0]
            for ry, wy in ((r0, 1.0 - fy), (r1, fy)):
                for xi, wx in ((x0, 1.0 - fx), (x1, fx)):
                    if wx == 0.0:
                        continue
                    w = wx * wy
                    if w == 0.0:
                        continue
                    b, g, r, a = ry[xi * 4], ry[xi * 4 + 1], ry[xi * 4 + 2], ry[xi * 4 + 3]
                    af = a / 255.0
                    acc[0] += b * w * af
                    acc[1] += g * w * af
                    acc[2] += r * w * af
                    acc[3] += a * w
            a_out = acc[3]
            if a_out <= 0.5:
                row_out += b"\x00\x00\x00\x00"
            else:
                k = 255.0 / a_out
                row_out += bytes((
                    min(255, int(round(acc[0] * k))),
                    min(255, int(round(acc[1] * k))),
                    min(255, int(round(acc[2] * k))),
                    min(255, int(round(a_out))),
                ))
        out.append(row_out)
    return out


def write_iconset(out_dir):
    """输出 macOS .iconset（16–512 直接渲染，1024 由 512 放大）。

    之后用 `iconutil -c icns <out_dir>` 生成 .icns。
    """
    os.makedirs(out_dir, exist_ok=True)
    cache = {}
    src512 = None
    for name, size, ss in ICONSET:
        if ss is None:
            rows = upscale2(src512, size)
        else:
            key = (size, ss)
            if key not in cache:
                cache[key] = bgra_rows_to_rgba(render(size, ss))
            rows = cache[key]
            if size == 512:
                src512 = rows
        open(os.path.join(out_dir, name), "wb").write(png_bytes(size, rows))
    print(f"wrote {out_dir}")


def main(out_ico, out_preview=None, sizes=None):
    sizes = sizes or SIZES
    payloads = []
    for size in sizes:
        ss = 8 if size <= 48 else 4
        rows = render(size, ss)
        payloads.append((size, dib_entry(size, rows)))
        if out_preview and size == 256:
            open(out_preview, "wb").write(png_bytes(size, bgra_rows_to_rgba(rows)))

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
