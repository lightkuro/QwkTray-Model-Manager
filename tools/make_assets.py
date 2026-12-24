"""Draw QwkTray's logo and generate the image assets from it.

usage: python tools/make_assets.py
Writes assets/ (tray icons per status and size, app.ico, logo.png, logo-bare.png, icon layers) and any ui/icons/*.svg that is missing.
"""
from pathlib import Path

from PIL import Image, ImageDraw, ImageEnhance

ROOT = Path(__file__).resolve().parent.parent
ASSETS = ROOT / "assets"
ICONS = ROOT / "ui" / "icons"
ASSETS.mkdir(exist_ok=True)
ICONS.mkdir(parents=True, exist_ok=True)

TRAY_SIZES = [16, 20, 24, 28, 32, 40, 48, 64]
STATUS = {"ready": (16, 185, 129), "busy": (245, 158, 11), "idle": (120, 124, 140), "down": (120, 124, 140), "error": (239, 68, 68)}
# idle = server up but model unloaded (VRAM free): grey dot on the normal tile; down = stopped: grey dot, faded tile

# The logo, on a 256 x 256 grid: a square face over a tray whose right end is a dot. The dot carries the status.
TILE = ((125, 69, 234), (67, 19, 159))  # top left, bottom right
FACE = (216, 210, 232)                  # also in src/icons.rs
DOT = (47, 224, 160)                    # the app's own icon
SMALL_DOT = (202, 199, 27)              # x, y, radius
LIVE_DOT = (202, 200, 42)               # bigger, so its colour shows at 16 px; also in ui/app.slint (LogoDot)
K = 8                                   # drawn this much larger, then shrunk
S = 256 * K


def gradient(c1, c2):
    small = Image.new("RGB", (256, 256))
    small.putdata([tuple(round(a + (b - a) * (x + y) / 510) for a, b in zip(c1, c2)) for y in range(256) for x in range(256)])
    return small.resize((S, S), Image.BICUBIC)


def tile():
    img = gradient(*TILE).convert("RGBA")
    mask = Image.new("L", (S, S), 0)
    ImageDraw.Draw(mask).rounded_rectangle([0, 0, S - 1, S - 1], radius=58 * K, fill=255)
    img.putalpha(mask)
    return img


def circle(d, x, y, r, fill):
    d.ellipse([(x - r) * K, (y - r) * K, (x + r) * K - 1, (y + r) * K - 1], fill=fill)


def glyph(live=False, tiny=False):
    """The face and the tray, without the dot. `live`: leave room for the bigger dot. `tiny`: for 16 px, where every
    edge sits on a whole pixel (16 units) so the eyes stay apart."""
    m = Image.new("L", (S, S), 0)
    d = ImageDraw.Draw(m)

    def box(x, y, w, h, r, fill):
        d.rounded_rectangle([x * K, y * K, (x + w) * K - 1, (y + h) * K - 1], radius=r * K, fill=fill)

    if tiny:
        box(16, 164, 26, 60, 12, 255)
        box(16, 194, 144, 30, 12, 255)
        box(48, 32, 160, 144, 50, 255)
        box(76, 60, 104, 88, 24, 0)
        for x in (96, 144):
            box(x, 80, 16, 48, 0, 255)
        if live:
            x, y, r = LIVE_DOT
            circle(d, x, y, r + 13, 0)
        return m
    # the tray: an upright, a quarter turn, then flat, 22 thick with round ends
    circle(d, 38, 176, 11, 255)
    box(27, 176, 22, 8, 0, 255)
    d.pieslice([(62 - 35) * K, (184 - 35) * K, (62 + 35) * K - 1, (184 + 35) * K - 1], 90, 180, fill=255)
    d.pieslice([(62 - 13) * K, (184 - 13) * K, (62 + 13) * K - 1, (184 + 13) * K - 1], 90, 180, fill=0)
    end = 140 if live else 150
    box(62, 197, end - 62, 22, 0, 255)
    circle(d, end, 208, 11, 255)
    # the face
    box(58, 34, 140, 132, 50, 255)
    box(82, 58, 92, 84, 32.7, 0)
    for x in (107, 149):
        box(x - 10, 79, 20, 42, 10, 255)
    if live:
        x, y, r = LIVE_DOT
        circle(d, x, y, r + 13, 0)
    return m


def logo(dot=DOT, live=False, faded=False, tiny=False):
    img = tile()
    if faded:
        alpha = img.getchannel("A")
        img = ImageEnhance.Color(img.convert("RGB")).enhance(0.35).convert("RGBA")
        img.putalpha(alpha)
    face = Image.new("RGBA", (S, S), FACE + (255,))
    face.putalpha(glyph(live, tiny))
    img.alpha_composite(face)
    if dot:
        circle(ImageDraw.Draw(img), *(LIVE_DOT if live else SMALL_DOT), dot + (255,))
    return img


def shrink(img, px):
    return img.convert("RGBa").resize((px, px), Image.LANCZOS).convert("RGBA")


for st, rgb in STATUS.items():
    big, tiny = (logo(rgb, live=True, faded=st == "down", tiny=t) for t in (False, True))
    for px in TRAY_SIZES:
        shrink(tiny if px == 16 else big, px).save(ASSETS / f"tray-{st}-{px}.png")

# Layers for icons drawn at runtime (icon styles "color" and "pie"): the bare tile as raw RGBA and the logo, dot
# included, as a raw alpha mask, per tray size, so the exe composes them without an image decoder.
bare = tile()
whole, whole_tiny = glyph(), glyph(tiny=True)
for g in (whole, whole_tiny):
    circle(ImageDraw.Draw(g), *SMALL_DOT, 255)
for px in TRAY_SIZES:
    (ASSETS / f"layer-tile-{px}.rgba").write_bytes(shrink(bare, px).tobytes())
    (ASSETS / f"layer-glyph-{px}.a").write_bytes((whole_tiny if px == 16 else whole).resize((px, px), Image.LANCZOS).tobytes())

app = logo()
sizes = [16, 20, 24, 32, 40, 48, 64, 128, 256]
imgs = [shrink(logo(tiny=True) if s == 16 else app, s) for s in sizes]
imgs[-1].save(ASSETS / "app.ico", format="ICO", sizes=[(s, s) for s in sizes], append_images=imgs[:-1])
shrink(app, 128).save(ASSETS / "logo.png")
# without the dot: the panel and the mini widget draw a live one in its place
shrink(logo(None, live=True), 128).save(ASSETS / "logo-bare.png")

# UI symbols (20x20 viewBox, drawn in black; Slint recolours them with `colorize`)
SVG = {
    "play": '<path d="M6 4.2v11.6c0 .6.7 1 1.2.7l9-5.8c.5-.3.5-1 0-1.3l-9-5.8C6.7 3.2 6 3.6 6 4.2z" fill="#000"/>',
    "stop": '<rect x="5" y="5" width="10" height="10" rx="2" fill="#000"/>',
    "restart": '<path d="M15.5 10a5.5 5.5 0 1 1-1.6-3.9M15.5 3.5v3h-3" fill="none" stroke="#000" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"/>',
    "code": '<path d="M7 6 3 10l4 4M13 6l4 4-4 4" fill="none" stroke="#000" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"/>',
    "gear": '<circle cx="10" cy="10" r="2.6" fill="none" stroke="#000" stroke-width="1.5"/><path d="M7.69 4.57L8.22 2.30L11.78 2.30L12.31 4.57L13.55 5.29L15.78 4.61L17.55 7.69L15.86 9.28L15.86 10.72L17.55 12.31L15.78 15.39L13.55 14.71L12.31 15.43L11.78 17.70L8.22 17.70L7.69 15.43L6.45 14.71L4.22 15.39L2.45 12.31L4.14 10.72L4.14 9.28L2.45 7.69L4.22 4.61L6.45 5.29z" fill="none" stroke="#000" stroke-width="1.5" stroke-linejoin="round"/>',
    "menu": '<path d="M3 5.5h14M3 10h14M3 14.5h14" stroke="#000" stroke-width="1.6" stroke-linecap="round"/>',
    "pulse": '<path d="M2.5 10h3l2-5 3.5 10 2-5h4.5" fill="none" stroke="#000" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"/>',
    "folder": '<path d="M2.8 6.2c0-.9.7-1.7 1.7-1.7h3.2l1.6 1.7h6.2c.9 0 1.7.7 1.7 1.7v6.4c0 .9-.7 1.7-1.7 1.7H4.5c-.9 0-1.7-.7-1.7-1.7z" fill="none" stroke="#000" stroke-width="1.5" stroke-linejoin="round"/>',
    "copy": '<rect x="7" y="7" width="9.5" height="9.5" rx="2" fill="none" stroke="#000" stroke-width="1.5"/><path d="M13 7V5.2c0-.9-.7-1.7-1.7-1.7H5.2c-.9 0-1.7.7-1.7 1.7v6.1c0 .9.7 1.7 1.7 1.7H7" fill="none" stroke="#000" stroke-width="1.5"/>',
    "quit": '<path d="M10 3v6M6.2 5.6a6 6 0 1 0 7.6 0" fill="none" stroke="#000" stroke-width="1.6" stroke-linecap="round"/>',
    "back": '<path d="M12 4.5 6.5 10l5.5 5.5" fill="none" stroke="#000" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"/>',
    "temp": '<path d="M8 11.5V4.5a2 2 0 1 1 4 0v7a3.5 3.5 0 1 1-4 0z" fill="none" stroke="#000" stroke-width="1.6"/>',
    "requests": '<path d="M4 7h11m-3-3 3 3-3 3M16 13H5m3-3-3 3 3 3" fill="none" stroke="#000" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"/>',
    "clock": '<circle cx="10" cy="10" r="7" fill="none" stroke="#000" stroke-width="1.6"/><path d="M10 6v4l2.5 2" fill="none" stroke="#000" stroke-width="1.6" stroke-linecap="round"/>',
    "moon": '<path d="M16 12.5A6.5 6.5 0 0 1 7.5 4a6.5 6.5 0 1 0 8.5 8.5z" fill="none" stroke="#000" stroke-width="1.6" stroke-linejoin="round"/>',
    "spinner": '<path d="M10 3a7 7 0 1 1-7 7" fill="none" stroke="#000" stroke-width="2.2" stroke-linecap="round"/>',
    "close": '<path d="M5 5l10 10M15 5L5 15" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round"/>',
    "globe": '<circle cx="10" cy="10" r="7.2" fill="none" stroke="#000" stroke-width="1.6"/><path d="M2.8 10h14.4M10 2.8c2 2 3 4.4 3 7.2s-1 5.2-3 7.2M10 2.8c-2 2-3 4.4-3 7.2s1 5.2 3 7.2" fill="none" stroke="#000" stroke-width="1.6"/>',
    "drag": '<g fill="#000"><circle cx="7" cy="5" r="1.4"/><circle cx="13" cy="5" r="1.4"/><circle cx="7" cy="10" r="1.4"/><circle cx="13" cy="10" r="1.4"/><circle cx="7" cy="15" r="1.4"/><circle cx="13" cy="15" r="1.4"/></g>',
    "pin": '<path d="M12.5 2.8l4.7 4.7-1.6 .9-3.3 3.3.3 3.6-1.4 1.4-3.2-3.2-4 4-1-1 4-4-3.2-3.2 1.4-1.4 3.6.3 3.3-3.3z" fill="#000"/>',
    "warn": '<path d="M10 3.5 2.8 16h14.4z" fill="none" stroke="#000" stroke-width="1.6" stroke-linejoin="round"/><path d="M10 8.5v3.2M10 13.8v.1" stroke="#000" stroke-width="1.7" stroke-linecap="round"/>',
}
for name, body in SVG.items():
    if (ICONS / f"{name}.svg").exists():
        continue  # some were changed by hand since
    (ICONS / f"{name}.svg").write_text(f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20">{body}</svg>', encoding="utf-8")
print("assets written:", len(list(ASSETS.iterdir())), "files;", len(SVG), "svg icons")
