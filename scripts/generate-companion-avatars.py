#!/usr/bin/env python3
"""Generates the companion avatar PNGs for AgentOS identity packages.

Stdlib only. Pure SDF shape composition with 4x supersampling.

Outputs:
  assets/discord/agentos-bot-avatar-v2.png  (Orbi source asset)
  identities/orbi/avatar.png                (copy inside the identity package)
  identities/neutral/avatar.png             (built-in neutral fallback)

Re-run whenever the art changes; do not hand-edit the binary files.
"""

import math
import struct
import zlib
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


def clamp(value, low=0.0, high=1.0):
    return max(low, min(high, value))


def circle(cx, cy, r, point):
    return math.hypot(point[0] - cx, point[1] - cy) - r


def seg_capsule(a, b, w, point):
    (x1, y1), (x2, y2) = a, b
    dx, dy = x2 - x1, y2 - y1
    length_sq = dx * dx + dy * dy
    t = 0.0 if length_sq == 0 else clamp(((point[0] - x1) * dx + (point[1] - y1) * dy) / length_sq)
    return math.hypot(point[0] - (x1 + dx * t), point[1] - (y1 + dy * t)) - w


def ring(cx, cy, r, w, point):
    return abs(math.hypot(point[0] - cx, point[1] - cy) - r) - w


def hexrgb(value):
    value = value.lstrip("#")
    return tuple(int(value[i : i + 2], 16) for i in (0, 2, 4))


def draw(shapes, size, samples=4):
    """shapes: list of (sdf, hex) rendered bottom-up (first is the backdrop)."""
    canvas = [[None] * size for _ in range(size)]
    unit = 1.0 / size / samples  # one samples-th of a pixel, in point units
    for y in range(size):
        for x in range(size):
            color = hexrgb(shapes[0][1])
            px = (x + 0.5) / size
            py = (y + 0.5) / size
            for fn, hg in shapes[1:]:
                cov = 0
                for sx in range(samples):
                    for sy in range(samples):
                        sp = (px + (sx - (samples - 1) / 2) * unit,
                              py + (sy - (samples - 1) / 2) * unit)
                        if fn(sp) <= 0:
                            cov += 1
                cov /= samples * samples
                if cov > 0:
                    fc = hexrgb(hg)
                    color = tuple(
                        color[c] + (fc[c] - color[c]) * cov for c in range(3)
                    )
            canvas[y][x] = (
                int(clamp(color[0] / 255) * 255),
                int(clamp(color[1] / 255) * 255),
                int(clamp(color[2] / 255) * 255),
                255,
            )
    return canvas


def write_png(path, canvas):
    size = len(canvas)
    raw = bytearray()
    for row in canvas:
        raw.append(0)  # filter: none
        for px in row:
            raw.extend(px)
    ihdr = struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0)
    idat = zlib.compress(bytes(raw), 9)
    out = b"\x89PNG\r\n\x1a\n"
    for tag, payload in (b"IHDR", ihdr), (b"IDAT", idat):
        out += struct.pack(">I", len(payload)) + tag + payload
        out += struct.pack(">I", zlib.crc32(tag + payload))
    out += struct.pack(">I", 0) + b"IEND"
    Path(path).write_bytes(out)
    print(f"wrote {path} ({len(out)} bytes, {size}x{size})")


# ---------- Orbi: charcoal orbital creature, luminous eyes, mint light ---------- #

ORBI_BG = "14151F"
ORBI_BODY = "2E2F3A"   # charcoal
ORBI_BODY_EDGE = "3D3E4C"
ORBI_EYE = "EAF8F1"    # luminous sclera
ORBI_PUPIL = "0E1017"
ORBI_TIP = "6C63FF"    # primary purple antenna tips
ORBI_LIGHT = "62F6C5"  # mint status light


def orbi_shapes():
    shapes = [("bg", ORBI_BG)]
    # Antennae (behind the body cap line)
    shapes.append((lambda p: seg_capsule((0.42, 0.40), (0.345, 0.185), 0.017, p), ORBI_BODY))
    shapes.append((lambda p: seg_capsule((0.58, 0.40), (0.655, 0.185), 0.017, p), ORBI_BODY))
    # Dome head/body: circle with a soft edge ring
    shapes.append((lambda p: circle(0.5, 0.575, 0.335, p), ORBI_BODY))
    shapes.append((lambda p: ring(0.5, 0.575, 0.322, 0.012, p), ORBI_BODY_EDGE))
    # Antenna tips above the dome
    shapes.append((lambda p: circle(0.345, 0.175, 0.030, p), ORBI_TIP))
    shapes.append((lambda p: circle(0.655, 0.175, 0.030, p), ORBI_TIP))
    # Eyes
    shapes.append((lambda p: circle(0.415, 0.545, 0.062, p), ORBI_EYE))
    shapes.append((lambda p: circle(0.585, 0.545, 0.062, p), ORBI_EYE))
    shapes.append((lambda p: circle(0.428, 0.558, 0.026, p), ORBI_PUPIL))
    shapes.append((lambda p: circle(0.598, 0.558, 0.026, p), ORBI_PUPIL))
    shapes.append((lambda p: circle(0.453, 0.530, 0.010, p), "FFFFFF"))
    shapes.append((lambda p: circle(0.623, 0.530, 0.010, p), "FFFFFF"))
    # Mint status light + halo
    shapes.append((lambda p: circle(0.5, 0.700, 0.052, p), "1A4A3B"))
    shapes.append((lambda p: circle(0.5, 0.700, 0.034, p), ORBI_LIGHT))
    return shapes


ORBI = [s for s in orbi_shapes()]


def main():
    out_dir = ROOT / "identities" / "orbi"
    out_dir.mkdir(parents=True, exist_ok=True)
    (ROOT / "assets" / "discord").mkdir(parents=True, exist_ok=True)

    orbi = draw(ORBI, 512)

    write_png(ROOT / "assets" / "discord" / "agentos-bot-avatar-v2.png", orbi)
    write_png(out_dir / "avatar.png", orbi)
    print("note: the neutral fallback identity ships without an avatar")


if __name__ == "__main__":
    main()
