"""Draws the Brightwork app icon: a warm-to-cool gradient tile with a white four-point sparkle
and a small one beside it. Anti-aliased by supersampling; no libraries needed.

    python3 tools/make_icon.py out.png 256        one PNG
    python3 tools/make_icon.py --ico out.ico      Windows icon, 16-256 px
"""
import math, struct, sys, zlib

def sparkle(x, y, cx, cy, r):
    """Inside a four-point star (an astroid), plus how close to its centre (0..1)."""
    dx, dy = abs(x - cx) / r, abs(y - cy) / r
    v = dx ** (2 / 3) + dy ** (2 / 3) if (dx or dy) else 0.0
    return v <= 1.0

def lerp(a, b, t):
    return [a[i] + (b[i] - a[i]) * t for i in range(3)]

STOPS = [(0.0, (46, 91, 255)), (0.55, (150, 70, 240)), (1.0, (255, 140, 70))]

def gradient(t):
    t = min(max(t, 0.0), 1.0)
    for (t0, c0), (t1, c1) in zip(STOPS, STOPS[1:]):
        if t <= t1:
            return lerp(c0, c1, (t - t0) / (t1 - t0))
    return list(STOPS[-1][1])

def sample(fx, fy, margin):
    """Colour (r, g, b, a) at a point in 0..1 icon space."""
    # rounded tile
    lo, hi, rad = margin, 1 - margin, 0.2 * (1 - 2 * margin)
    qx = min(max(fx, lo + rad), hi - rad)
    qy = min(max(fy, lo + rad), hi - rad)
    if math.hypot(fx - qx, fy - qy) > rad or not (lo <= fx <= hi and lo <= fy <= hi):
        return (0, 0, 0, 0)
    c = gradient((fx + fy) / 2)
    # soft light behind the big sparkle
    g = max(0.0, 1.0 - math.hypot(fx - 0.44, fy - 0.56) / 0.42) ** 2 * 0.45
    c = [v + (255 - v) * g for v in c]
    if sparkle(fx, fy, 0.44, 0.56, 0.31) or sparkle(fx, fy, 0.73, 0.29, 0.12):
        c = [255, 255, 255]
    return (c[0], c[1], c[2], 255)

def render(n, ss=4):
    # small icons get a slightly bigger margin-free tile so they read at 16 px
    margin = 0.0 if n <= 32 else 0.03
    out = bytearray()
    for y in range(n):
        for x in range(n):
            acc = [0.0, 0.0, 0.0, 0.0]
            for sy in range(ss):
                for sx in range(ss):
                    r, g, b, a = sample((x + (sx + 0.5) / ss) / n, (y + (sy + 0.5) / ss) / n, margin)
                    acc[0] += r * a; acc[1] += g * a; acc[2] += b * a; acc[3] += a
            a = acc[3] / (ss * ss)
            px = [acc[i] / acc[3] if acc[3] else 0 for i in range(3)]
            out += bytes(int(min(max(v, 0), 255) + 0.5) for v in px) + bytes([int(a + 0.5)])
    return bytes(out)

def png(n, rgba):
    rows = b"".join(b"\x00" + rgba[y * n * 4:(y + 1) * n * 4] for y in range(n))
    chunk = lambda t, d: struct.pack(">I", len(d)) + t + d + struct.pack(">I", zlib.crc32(t + d) & 0xFFFFFFFF)
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", n, n, 8, 6, 0, 0, 0)) + chunk(b"IDAT", zlib.compress(rows, 9)) + chunk(b"IEND", b"")

if __name__ == "__main__":
    if sys.argv[1] == "--ico":
        sizes = [16, 24, 32, 48, 64, 128, 256]
        images = [png(n, render(n)) for n in sizes]
        head = struct.pack("<HHH", 0, 1, len(sizes))
        offset = 6 + 16 * len(sizes)
        entries = b""
        for n, data in zip(sizes, images):
            entries += struct.pack("<BBBBHHII", n % 256, n % 256, 0, 0, 1, 32, len(data), offset)
            offset += len(data)
        open(sys.argv[2], "wb").write(head + entries + b"".join(images))
    else:
        n = int(sys.argv[2]) if len(sys.argv) > 2 else 256
        open(sys.argv[1], "wb").write(png(n, render(n)))
