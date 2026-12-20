"""Render DeskSurf's app icon: windows/DeskSurf.App/DeskSurf.ico and docs/assets/desksurf-icon.png.

Run with any Python that has Pillow: python windows/deployment/make_icon.py
"""

import itertools
import math
from pathlib import Path

from PIL import Image, ImageChops, ImageDraw, ImageFilter

ROOT = Path(__file__).resolve().parents[2]
SS = 4096  # supersampled master; every coordinate below is on a 1024 grid
TOP, BOTTOM = (86, 132, 255), (20, 44, 170)
WAVE = (120, 226, 255)
ICO_SIZES = (16, 20, 24, 32, 40, 48, 64, 128, 256)


def _s(v: float) -> float:
    return v * SS / 1024


def _tile(inset: float, radius: float) -> Image.Image:
    column = Image.new("RGBA", (1, SS))
    for y in range(SS):
        t = y / (SS - 1)
        column.putpixel((0, y), tuple(round(a + (b - a) * t) for a, b in zip(TOP, BOTTOM, strict=True)) + (255,))
    gradient = column.resize((SS, SS))
    mask = Image.new("L", (SS, SS), 0)
    ImageDraw.Draw(mask).rounded_rectangle(
        (_s(inset), _s(inset), SS - _s(inset), SS - _s(inset)), radius=_s(radius), fill=255)
    # Soft highlight on the upper half for depth.
    sheen = Image.new("L", (SS, SS), 0)
    ImageDraw.Draw(sheen).ellipse((_s(-200), _s(-560), _s(1224), _s(470)), fill=30)
    sheen = sheen.filter(ImageFilter.GaussianBlur(_s(60)))
    white = Image.new("RGBA", (SS, SS), (255, 255, 255, 255))
    gradient = Image.composite(white, gradient, sheen)
    gradient.putalpha(mask)
    return gradient


# A round-capped stroke stamped as dense circles: clean joins along curves, unlike ImageDraw.line.
def _stroke(draw: ImageDraw.ImageDraw, points: list[tuple[float, float]], width: float, fill: tuple) -> None:
    r = _s(width) / 2
    for (x0, y0), (x1, y1) in itertools.pairwise(points):
        steps = max(1, round(math.dist((x0, y0), (x1, y1))))
        for i in range(steps + 1):
            x, y = _s(x0 + (x1 - x0) * i / steps), _s(y0 + (y1 - y0) * i / steps)
            draw.ellipse((x - r, y - r, x + r, y + r), fill=fill)


def _master(simple: bool) -> Image.Image:
    image = _tile(inset=24 if simple else 56, radius=200 if simple else 220)
    glyph = Image.new("RGBA", (SS, SS), (0, 0, 0, 0))
    draw = ImageDraw.Draw(glyph)
    if simple:
        _stroke(draw, [(250, 380), (512, 640), (774, 380)], 170, (255, 255, 255, 255))
    else:
        _stroke(draw, [(300, 330), (512, 540), (724, 330)], 124, (255, 255, 255, 255))
        wave = [(x, 740 - 30 * math.sin((x - 300) / 424 * 2 * math.pi)) for x in range(300, 725, 2)]
        _stroke(draw, wave, 72, WAVE + (255,))
    # Keep the glyph inside the tile's rounded corners.
    glyph.putalpha(ImageChops.multiply(glyph.getchannel("A"), image.getchannel("A")))
    return Image.alpha_composite(image, glyph)


def main() -> None:
    full, simple = _master(simple=False), _master(simple=True)
    frames = [(simple if size <= 24 else full).resize((size, size), Image.Resampling.LANCZOS) for size in ICO_SIZES]
    frames[-1].save(ROOT / "windows/DeskSurf.App/DeskSurf.ico", sizes=[(s, s) for s in ICO_SIZES], append_images=frames[:-1])
    frames[-1].save(ROOT / "docs/assets/desksurf-icon.png")


if __name__ == "__main__":
    main()
