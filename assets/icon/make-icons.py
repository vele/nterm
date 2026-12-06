#!/usr/bin/env python3
"""Draws nterm's icon: the pixel prompt from the intro on a dark rounded square.

Writes nterm.png (1024), nterm-256.png, nterm-64.png, nterm.ico and nterm.icns
next to this script. Needs Pillow. Run: python3 assets/icon/make-icons.py
"""
from pathlib import Path
from PIL import Image, ImageDraw, ImageFilter

HERE = Path(__file__).resolve().parent
BLUE, PURPLE, ORANGE = (143, 180, 255), (196, 155, 245), (217, 119, 87)

# A 14×14 grid: the 5×7 chevron from the intro, and a cursor bar, centered.
GRID = 14
CHEVRON = ["X....", ".X...", "..X..", "...X.", "..X..", ".X...", "X...."]
CELLS = [(2 + c, 3 + r) for r, row in enumerate(CHEVRON) for c, ch in enumerate(row) if ch == "X"]
CURSOR = [(8 + c, 9) for c in range(4)]


def mix(a, b, t):
    return tuple(round(x + (y - x) * t) for x, y in zip(a, b))


def color_at(col):
    t = (col - 2) / 9
    return mix(BLUE, PURPLE, t * 2) if t < 0.5 else mix(PURPLE, ORANGE, (t - 0.5) * 2)


def draw(size):
    ss = 4  # supersample
    n = size * ss
    img = Image.new("RGBA", (n, n), (0, 0, 0, 0))
    d = ImageDraw.Draw(img)
    # Small icons fill the square; big ones leave the margin macOS expects.
    margin = 0 if size <= 48 else round(n * 0.06)
    radius = round((n - 2 * margin) * 0.22)
    box = [margin, margin, n - margin - 1, n - margin - 1]
    # Vertical gradient background.
    bg = Image.new("RGBA", (n, n))
    for y in range(n):
        bg.paste(mix((32, 36, 56), (13, 15, 22), y / n) + (255,), (0, y, n, y + 1))
    mask = Image.new("L", (n, n), 0)
    ImageDraw.Draw(mask).rounded_rectangle(box, radius, fill=255)
    img.paste(bg, (0, 0), mask)
    d.rounded_rectangle(box, radius, outline=(255, 255, 255, 38), width=max(ss, round(n * 0.008)))

    inner = n - 2 * margin
    cell = inner / GRID
    gap = 0 if size <= 32 else cell * 0.1
    r = 0 if size <= 32 else cell * 0.28
    # Soft glow behind the glyphs: the pixels themselves, blurred.
    if size > 32:
        glow = Image.new("RGBA", (n, n), (0, 0, 0, 0))
        gd = ImageDraw.Draw(glow)
        for (c, row) in CELLS + CURSOR:
            x, y = margin + c * cell, margin + (row + 0.5) * cell
            col = ORANGE if (c, row) in CURSOR else color_at(c)
            gd.rectangle([x, y, x + cell, y + cell], fill=col + (190,))
        glow = glow.filter(ImageFilter.GaussianBlur(cell * 0.8))
        img = Image.alpha_composite(img, Image.composite(glow, Image.new("RGBA", (n, n)), mask))
    d = ImageDraw.Draw(img)
    for (c, row) in CELLS + CURSOR:
        x, y = margin + c * cell + gap / 2, margin + (row + 0.5) * cell + gap / 2
        col = ORANGE if (c, row) in CURSOR else color_at(c)
        d.rounded_rectangle([x, y, x + cell - gap, y + cell - gap], r, fill=col + (255,))
    return img.resize((size, size), Image.LANCZOS)


big = draw(1024)
big.save(HERE / "nterm.png")
draw(256).save(HERE / "nterm-256.png")
draw(64).save(HERE / "nterm-64.png")
ico_sizes = [16, 20, 24, 32, 40, 48, 64, 128, 256]
ico = [draw(s) for s in ico_sizes]
ico[-1].save(HERE / "nterm.ico", sizes=[(s, s) for s in ico_sizes], append_images=ico[:-1])
icns = [draw(s) for s in [16, 32, 64, 128, 256, 512]]
big.save(HERE / "nterm.icns", append_images=icns)
print("wrote icons to", HERE)
