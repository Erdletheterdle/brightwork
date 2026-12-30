"""Writes the launcher icon (same design as icons::app_icon, at 192 px)."""
import struct, sys, zlib, math
n = 192
rows = []
for y in range(n):
    row = bytearray([0])
    for x in range(n):
        fx, fy = x / n, y / n
        r = 36.0
        cx = min(max(x, r), n - r); cy = min(max(y, r), n - r)
        inside = math.hypot(x - cx, y - cy) <= r
        d = math.hypot(fx - 0.62, fy - 0.38)
        glow = min(max(1.0 - d * 3.2, 0.0), 1.0)
        base = [40 + 200 * fx, 90 + 60 * (1 - fy), 200 - 120 * fx]
        row += bytes(int(min(max(c + (255 - c) * glow, 0), 255)) for c in base) + bytes([255 if inside else 0])
    rows.append(bytes(row))
def chunk(t, d): return struct.pack(">I", len(d)) + t + d + struct.pack(">I", zlib.crc32(t + d) & 0xffffffff)
png = b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", n, n, 8, 6, 0, 0, 0)) + chunk(b"IDAT", zlib.compress(b"".join(rows), 9)) + chunk(b"IEND", b"")
open(sys.argv[1], "wb").write(png)
