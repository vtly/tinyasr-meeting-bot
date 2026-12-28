#!/usr/bin/env python3
"""Рисует иконку приложения (AppIcon.icns) без внешних зависимостей.

Только стандартная библиотека Python: PNG собирается вручную (zlib + struct),
затем sips/iconutil из macOS делают .icns. Результат: macos/AppIcon.icns.
Запуск: python3 scripts/make_icon.py
"""
from __future__ import annotations

import math
import shutil
import struct
import subprocess
import sys
import tempfile
import zlib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
OUT_ICNS = ROOT / "macos" / "AppIcon.icns"
SIZE = 1024


def smoothstep(e0: float, e1: float, x: float) -> float:
    if e0 == e1:
        return 0.0 if x < e0 else 1.0
    t = max(0.0, min(1.0, (x - e0) / (e1 - e0)))
    return t * t * (3.0 - 2.0 * t)


def sd_round_rect(px: float, py: float, cx: float, cy: float, hx: float, hy: float, r: float) -> float:
    qx = abs(px - cx) - (hx - r)
    qy = abs(py - cy) - (hy - r)
    return math.hypot(max(qx, 0.0), max(qy, 0.0)) + min(max(qx, qy), 0.0) - r


def sd_segment(px: float, py: float, ax: float, ay: float, bx: float, by: float) -> float:
    pax, pay = px - ax, py - ay
    bax, bay = bx - ax, by - ay
    h = max(0.0, min(1.0, (pax * bax + pay * bay) / (bax * bax + bay * bay)))
    return math.hypot(pax - bax * h, pay - bay * h)


def sd_arc_bottom(px: float, py: float, cx: float, cy: float, r: float, y_min: float) -> float:
    """Расстояние до нижней полуокружности радиуса r (дуга от 0 до 180 градусов)."""
    if py >= y_min:
        return abs(math.hypot(px - cx, py - cy) - r)
    # ближе всего — один из концов дуги
    return min(math.hypot(px - (cx - r), py - y_min), math.hypot(px - (cx + r), py - y_min))


def render_pixel(x: float, y: float) -> tuple[int, int, int, int]:
    # Фон: скруглённый квадрат с градиентом синий → фиолетовый.
    bg = sd_round_rect(x, y, 512, 512, 432, 432, 185)
    bg_cover = smoothstep(1.5, -1.5, bg)
    t = max(0.0, min(1.0, (x + y) / 2048.0))
    r0, g0, b0 = 47.0, 107.0, 255.0
    r1, g1, b1 = 123.0, 63.0, 228.0
    r = r0 + (r1 - r0) * t
    g = g0 + (g1 - g0) * t
    b = b0 + (b1 - b0) * t

    # Белый микрофон: капсула, дужка, стойка, основание.
    capsule = sd_round_rect(x, y, 512, 405, 104, 178, 104)
    arc = abs(sd_arc_bottom(x, y, 512, 415, 205, 415) - 19.0) if y >= 415 else 1e9
    # ограничим дугу по вертикали до y <= 625, ниже — только стойка
    if y > 625:
        arc = 1e9
    stem = sd_round_rect(x, y, 512, 690, 17, 62, 10)
    base = sd_round_rect(x, y, 512, 762, 128, 23, 22)
    mic = min(capsule, arc, stem, base)
    mic_cover = smoothstep(1.5, -1.5, mic)
    r = r + (255.0 - r) * mic_cover
    g = g + (255.0 - g) * mic_cover
    b = b + (255.0 - b) * mic_cover

    # Красная точка записи в правом верхнем углу.
    dot = math.hypot(x - 770.0, y - 262.0) - 62.0
    ring = abs(math.hypot(x - 770.0, y - 262.0) - 78.0) - 6.0
    dot_cover = smoothstep(1.5, -1.5, dot)
    r = r + (255.0 - r) * dot_cover * 0.95
    g = g + (72.0 - g) * dot_cover * 0.95
    b = b + (72.0 - b) * dot_cover * 0.95
    ring_cover = smoothstep(1.5, -1.5, ring)
    r = r + (255.0 - r) * ring_cover * 0.85
    g = g + (255.0 - g) * ring_cover * 0.85
    b = b + (255.0 - b) * ring_cover * 0.85

    alpha = bg_cover
    return (int(max(0.0, min(255.0, r))), int(max(0.0, min(255.0, g))), int(max(0.0, min(255.0, b))), int(alpha * 255.0))


def write_png(path: Path, width: int, height: int, rgba_rows: list[bytes]) -> None:
    raw = b"".join(b"\x00" + row for row in rgba_rows)

    def chunk(tag: bytes, data: bytes) -> bytes:
        return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", zlib.crc32(tag + data) & 0xFFFFFFFF)

    png = b"\x89PNG\r\n\x1a\n"
    png += chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 6, 0, 0, 0))
    png += chunk(b"IDAT", zlib.compress(raw, 9))
    png += chunk(b"IEND", b"")
    path.write_bytes(png)


def main() -> int:
    # Рисуем в 512×512 (с запасом качества для иконки), апскейл до 1024 делает sips.
    n = 512
    rows: list[bytes] = []
    scale = SIZE / n
    for j in range(n):
        row = bytearray()
        for i in range(n):
            px = (i + 0.5) * scale
            py = (j + 0.5) * scale
            r, g, b, a = render_pixel(px, py)
            row += bytes((r, g, b, a))
        rows.append(bytes(row))

    tmp = Path(tempfile.mkdtemp(prefix="tmbot-icon-"))
    try:
        big = tmp / "icon_1024.png"
        write_png(big, n, n, rows)
        iconset = tmp / "AppIcon.iconset"
        iconset.mkdir()
        specs = [
            ("icon_16x16.png", 16), ("icon_16x16@2x.png", 32),
            ("icon_32x32.png", 32), ("icon_32x32@2x.png", 64),
            ("icon_128x128.png", 128), ("icon_128x128@2x.png", 256),
            ("icon_256x256.png", 256), ("icon_256x256@2x.png", 512),
            ("icon_512x512.png", 512), ("icon_512x512@2x.png", 1024),
        ]
        for name, size in specs:
            subprocess.run(["sips", "-z", str(size), str(size), str(big), "--out", str(iconset / name)],
                           check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        OUT_ICNS.parent.mkdir(parents=True, exist_ok=True)
        subprocess.run(["iconutil", "-c", "icns", str(iconset), "-o", str(OUT_ICNS)], check=True)
        print(f"Иконка готова: {OUT_ICNS} ({OUT_ICNS.stat().st_size // 1024} КБ)")
    finally:
        shutil.rmtree(tmp, ignore_errors=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
