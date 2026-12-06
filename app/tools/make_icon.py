#!/usr/bin/env python3
"""生成 assets/icon.ico（纯标准库，不依赖 Pillow）。

用法：python tools/make_icon.py

图标含义：一个圆角方块里的「硬盘/盘符」——一条白色横条加一个状态灯。
托盘里只有 16px，所以形状必须极简：不要细线、不要渐变细节。

输出包含 16 / 24 / 32 / 48 / 64 / 256 六个尺寸，全部是 PNG 编码
（Vista 之后的 Windows 支持 PNG 图标，256px 必须用 PNG）。
"""

import math
import os
import struct
import zlib

SIZES = [16, 24, 32, 48, 64, 256]

# 配色：深蓝底 + 青绿状态灯。与界面强调色一致。
BG_TOP = (0x2B, 0x7C, 0xF6)
BG_BOTTOM = (0x1B, 0x4F, 0xD8)
FG = (0xFF, 0xFF, 0xFF)
LED = (0x4A, 0xE3, 0xA1)


def lerp(a, b, t):
    return a + (b - a) * t


def rounded_rect_cov(x, y, w, h, r):
    """点 (x, y) 是否落在圆角矩形内（返回覆盖率 0..1，用于抗锯齿）。"""
    # 到最近边的距离
    dx = min(x, w - x)
    dy = min(y, h - y)
    if dx <= 0 or dy <= 0:
        return 0.0
    if r <= 0:
        return 1.0
    cx = min(max(x, r), w - r)
    cy = min(max(y, r), h - r)
    d = math.hypot(x - cx, y - cy)
    return max(0.0, min(1.0, r - d + 0.5))


def sample(px, py, size):
    """在归一化坐标 (0..1) 上取一个像素的颜色，返回 (r, g, b, a)。"""
    # 背景圆角方块
    m = 0.06
    bx = (px - m) * size
    by = (py - m) * size
    bw = (1 - 2 * m) * size
    bg_cov = rounded_rect_cov(bx, by, bw, bw, bw * 0.24)
    if bg_cov <= 0:
        return (0, 0, 0, 0)

    t = (py - m) / (1 - 2 * m)
    t = max(0.0, min(1.0, t))
    r = lerp(BG_TOP[0], BG_BOTTOM[0], t)
    g = lerp(BG_TOP[1], BG_BOTTOM[1], t)
    b = lerp(BG_TOP[2], BG_BOTTOM[2], t)

    # 白色横条（盘体）
    bar_x0, bar_x1 = 0.26, 0.74
    bar_y0, bar_y1 = 0.34, 0.50
    sx = px * size
    sy = py * size
    bar_cov = rounded_rect_cov(
        sx - bar_x0 * size,
        sy - bar_y0 * size,
        (bar_x1 - bar_x0) * size,
        (bar_y1 - bar_y0) * size,
        (bar_y1 - bar_y0) * size * 0.5,
    )
    if bar_cov > 0:
        r = lerp(r, FG[0], bar_cov)
        g = lerp(g, FG[1], bar_cov)
        b = lerp(b, FG[2], bar_cov)

    # 状态灯（右下）
    led_cx, led_cy, led_r = 0.66, 0.66, 0.085
    d = math.hypot(px - led_cx, py - led_cy)
    led_cov = max(0.0, min(1.0, (led_r - d) * size + 0.5))
    if led_cov > 0:
        r = lerp(r, LED[0], led_cov)
        g = lerp(g, LED[1], led_cov)
        b = lerp(b, LED[2], led_cov)

    return (r, g, b, bg_cov * 255.0)


def render(size, ss=4):
    """超采样渲染一张 RGBA 图。"""
    rows = []
    for y in range(size):
        row = bytearray()
        for x in range(size):
            acc_r = acc_g = acc_b = acc_a = 0.0
            for sy in range(ss):
                for sx in range(ss):
                    px = (x + (sx + 0.5) / ss) / size
                    py = (y + (sy + 0.5) / ss) / size
                    r, g, b, a = sample(px, py, size)
                    # 预乘累加，避免半透明边缘发黑
                    acc_r += r * a
                    acc_g += g * a
                    acc_b += b * a
                    acc_a += a
            n = ss * ss
            a = acc_a / n
            if a > 0:
                row += bytes(
                    (
                        int(max(0, min(255, acc_r / acc_a))),
                        int(max(0, min(255, acc_g / acc_a))),
                        int(max(0, min(255, acc_b / acc_a))),
                        int(max(0, min(255, a))),
                    )
                )
            else:
                row += bytes((0, 0, 0, 0))
        rows.append(bytes(row))
    return rows


def png_bytes(rows, size):
    """把 RGBA 行数据编码成 PNG。"""
    raw = b"".join(b"\x00" + r for r in rows)

    def chunk(tag, data):
        c = struct.pack(">I", len(data)) + tag + data
        return c + struct.pack(">I", zlib.crc32(tag + data) & 0xFFFFFFFF)

    ihdr = struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0)
    return (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", ihdr)
        + chunk(b"IDAT", zlib.compress(raw, 9))
        + chunk(b"IEND", b"")
    )


def build_ico():
    images = []
    for s in SIZES:
        rows = render(s, ss=6 if s <= 64 else 3)
        images.append((s, png_bytes(rows, s)))

    header = struct.pack("<HHH", 0, 1, len(images))
    offset = 6 + 16 * len(images)
    entries = b""
    blobs = b""
    for s, data in images:
        w = 0 if s >= 256 else s
        h = 0 if s >= 256 else s
        entries += struct.pack(
            "<BBBBHHII", w, h, 0, 0, 1, 32, len(data), offset
        )
        blobs += data
        offset += len(data)
    return header + entries + blobs


def main():
    here = os.path.dirname(os.path.abspath(__file__))
    out = os.path.join(here, "..", "assets", "icon.ico")
    out = os.path.normpath(out)
    data = build_ico()
    with open(out, "wb") as f:
        f.write(data)
    print(f"写入 {out}（{len(data)} 字节，{len(SIZES)} 个尺寸）")


if __name__ == "__main__":
    main()
