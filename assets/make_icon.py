"""Draws the app icon: a treemap in the default heat gradient with an
activity line across it. Needs Pillow; run from the repository root:

    python3 assets/make_icon.py

Writes assets/icon.ico (the exe, installer and shortcuts) and
assets/icon.png (the window icon, loaded by src/main.rs).
"""

import io
import struct

from PIL import Image, ImageDraw

BACK = (24, 28, 36, 255)
# (x0, y0, x1, y1) in a unit square, color.
TILES = [
    ((0.00, 0.00, 0.56, 0.60), (49, 104, 176)),
    ((0.00, 0.60, 0.56, 1.00), (38, 140, 160)),
    ((0.56, 0.00, 1.00, 0.42), (66, 160, 100)),
    ((0.56, 0.42, 1.00, 0.74), (224, 140, 48)),
    ((0.56, 0.74, 1.00, 1.00), (208, 62, 48)),
]
PULSE = [(0.00, 0.56), (0.24, 0.56), (0.38, 0.22), (0.56, 0.82), (0.69, 0.42), (0.77, 0.56), (1.00, 0.56)]
SCALE = 8


def draw(size):
    n = size * SCALE
    img = Image.new("RGBA", (n, n), (0, 0, 0, 0))
    d = ImageDraw.Draw(img)
    d.rounded_rectangle((0, 0, n - 1, n - 1), radius=n * 0.2, fill=BACK)
    # Edges on whole output pixels, so tiles stay crisp when small.
    pad = max(1, round(size * 0.09))
    gap = max(1, round(size * 0.035))
    inner = size - 2 * pad
    at = lambda v: pad + round(v * inner)
    for (x0, y0, x1, y1), color in TILES:
        left = at(x0) + (gap if x0 > 0 else 0)
        top = at(y0) + (gap if y0 > 0 else 0)
        box = (left * SCALE, top * SCALE, at(x1) * SCALE - 1, at(y1) * SCALE - 1)
        d.rounded_rectangle(box, radius=n * (0.05 if size >= 32 else 0.03), fill=color)
    # The line is only noise below 32 px.
    if size >= 32:
        points = [((pad + x * inner) * SCALE, (pad + y * inner) * SCALE) for x, y in PULSE]
        for width, color in [(0.115, BACK), (0.06, (255, 255, 255, 255))]:
            w = n * width
            d.line(points, fill=color, width=round(w), joint="curve")
            for x, y in (points[0], points[-1]):
                d.ellipse((x - w / 2, y - w / 2, x + w / 2, y + w / 2), fill=color)
    return img.resize((size, size), Image.LANCZOS)


def png(img):
    out = io.BytesIO()
    img.save(out, "PNG", optimize=True)
    return out.getvalue()


def main():
    # Each size is drawn on its own rather than scaled from the largest.
    images = [(s, png(draw(s))) for s in (16, 20, 24, 32, 40, 48, 64, 128, 256)]
    offset = 6 + 16 * len(images)
    header = struct.pack("<HHH", 0, 1, len(images))
    for size, data in images:
        header += struct.pack("<BBBBHHII", size % 256, size % 256, 0, 0, 1, 32, len(data), offset)
        offset += len(data)
    with open("assets/icon.ico", "wb") as f:
        f.write(header + b"".join(data for _, data in images))
    with open("assets/icon.png", "wb") as f:
        f.write(dict(images)[128])


main()
