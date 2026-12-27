"""Draws Huroo's logo: a ferret's bandit mask, its eyes looking to the right, on a citron tile.

Run from the repo root: uv run --with resvg-py python brand/make.py
Writes the SVG masters in brand/, the app icon Apps/macOS/Huroo.icon, and the website's copies and
PNG icons. The mask is cubic curves and ellipses on a 256 grid, so it stays exact at any size;
the wordmark is Bricolage Grotesque ExtraBold, outlined once into brand/wordmark.path.
"""

import json
import math
import re
import struct
import subprocess
from pathlib import Path

import resvg_py

ROOT = Path(__file__).resolve().parent.parent
BRAND = ROOT / "brand"
ICON = ROOT / "Apps/macOS/Huroo.icon"
WEBSITE = ROOT / "website"

CITRON = "#D9F24A"
CITRON_DEEP = "#C6E236"
INK = "#121212"
NIGHT_TOP, NIGHT_BOTTOM = "#262626", "#101010"
PAPER = "#FAFAF5"


# The mask's right half on the 256 grid, from the top of the bridge to its bottom.
RIGHT = [
    ((128, 106),),
    ((146, 92), (184, 84), (212, 94)),
    ((230, 100), (236, 120), (228, 140)),
    ((220, 160), (194, 170), (168, 166)),
    ((152, 164), (140, 156), (128, 154)),
]
# The eye holes (centre and tilt), and the pupils, shifted right and a bit down: the mask looks ahead.
EYES = [(92, 127, -8), (164, 127, 8)]
EYE_RX, EYE_RY = 22, 16.5
PUPIL_SHIFT = (8, 3)
PUPIL_R = 8
# Below 48 px the pupils grow, or they close up.
SMALL_PUPIL_R = 9.5
# Mask bounds, for the symbol's view box.
MASK_BOX = (20, 84, 216, 88)


def pt(p):
    return f"{p[0]:g} {p[1]:g}"


def mask_outline():
    """The right half, then the same half mirrored and walked backwards, from the bridge's bottom to its top."""
    d = f"M{pt(RIGHT[0][0])}" + "".join(f"C{pt(a)} {pt(b)} {pt(c)}" for a, b, c in RIGHT[1:])
    mirror = lambda p: (256 - p[0], p[1])
    for i in range(len(RIGHT) - 1, 0, -1):
        c1, c2, _ = RIGHT[i]
        start = RIGHT[i - 1][-1]
        d += f"C{pt(mirror(c2))} {pt(mirror(c1))} {pt(mirror(start))}"
    return d + "Z"


def ellipse(cx, cy, rx, ry, rot=0, hole=False):
    """An ellipse tilted by `rot` degrees; counter-clockwise ones cut holes in clockwise shapes."""
    sweep = 0 if hole else 1
    a = math.radians(rot)
    dx, dy = rx * math.cos(a), rx * math.sin(a)
    return (
        f"M{cx + dx:.2f} {cy + dy:.2f}A{rx:g} {ry:g} {rot:g} 1 {sweep} {cx - dx:.2f} {cy - dy:.2f}"
        f"A{rx:g} {ry:g} {rot:g} 1 {sweep} {cx + dx:.2f} {cy + dy:.2f}Z"
    )


def mask():
    return mask_outline() + "".join(ellipse(x, y, EYE_RX, EYE_RY, rot, hole=True) for x, y, rot in EYES)


def pupils(r=PUPIL_R):
    return "".join(ellipse(x + PUPIL_SHIFT[0], y + PUPIL_SHIFT[1], r, r) for x, y, _ in EYES)


def symbol(fill, scale=1.0, pupil_r=PUPIL_R):
    t = f' transform="translate(128 128) scale({scale:g}) translate(-128 -128)"' if scale != 1 else ""
    return f'<g{t} fill="{fill}"><path d="{mask()}"/><path d="{pupils(pupil_r)}"/></g>'


def gradient(gid, top, bottom):
    return (
        f'<linearGradient id="{gid}" x1="0" y1="0" x2="0" y2="1">'
        f'<stop offset="0" stop-color="{top}"/><stop offset="1" stop-color="{bottom}"/></linearGradient>'
    )


def tile(top, bottom, fill, scale=1.08, pupil_r=PUPIL_R, gid="tile"):
    """The mask on a rounded square, as the app icon reads outside macOS (web, README)."""
    return (
        f"<defs>{gradient(gid, top, bottom)}</defs>"
        f'<rect x="8" y="8" width="240" height="240" rx="56" fill="url(#{gid})"/>{symbol(fill, scale, pupil_r)}'
    )


def light_tile(**kw):
    return tile(CITRON, CITRON_DEEP, INK, **kw)


def dark_tile(**kw):
    return tile(NIGHT_TOP, NIGHT_BOTTOM, CITRON, **kw)


def full_bleed(scale):
    """The tile's colours edge to edge, for icons the platform rounds itself (iOS, Android)."""
    return f'<defs>{gradient("bleed", CITRON, CITRON_DEEP)}</defs><rect width="256" height="256" fill="url(#bleed)"/>{symbol(INK, scale)}'


# Wordmark: "huroo" in Bricolage Grotesque ExtraBold, outlined into brand/wordmark.path (font units, baseline 0).
WORD = (BRAND / "wordmark.path").read_text().splitlines()[-1]
O_STARTS = (1519, 2086)
# The pupils sit in the o's counters, shifted right and down like the mask's.
O_COUNTER = (283.5, -260.5)
O_PUPIL = (30, 34, 50)


def path_bounds(d):
    """Bounds of an absolute M/L/H/V/Q/C path; TrueType outlines keep their extremes on the curve."""
    xs, ys, x, y = [], [], 0.0, 0.0
    for cmd, args in re.findall(r"([MLHVQCZ])([^MLHVQCZ]*)", d):
        n = [float(v) for v in re.findall(r"-?\d+(?:\.\d+)?", args)]
        if cmd == "H":
            x = n[-1]
        elif cmd == "V":
            y = n[-1]
        elif n:
            x, y = n[-2], n[-1]
        else:
            continue
        xs.append(x)
        ys.append(y)
    return min(xs), min(ys), max(xs), max(ys)


WORD_LEFT, WORD_TOP, WORD_RIGHT, WORD_BOTTOM = path_bounds(WORD)
WORD_ASCENDER = 700


def word_pupils():
    px, py, r = O_PUPIL
    return "".join(ellipse(x + O_COUNTER[0] + px, O_COUNTER[1] + py, r, r) for x in O_STARTS)


def word(fill, scale, x, baseline):
    """The wordmark scaled from font units, its left edge at x and its baseline at `baseline`."""
    t = f"translate({x - WORD_LEFT * scale:.2f} {baseline:g}) scale({scale:g})"
    return f'<g fill="{fill}" transform="{t}"><path d="{WORD}"/><path d="{word_pupils()}"/></g>'


WORDMARK_SCALE = 0.2
WORDMARK_PAD = 8
WORDMARK_SIZE = (
    (WORD_RIGHT - WORD_LEFT) * WORDMARK_SCALE + 2 * WORDMARK_PAD,
    (WORD_BOTTOM - WORD_TOP) * WORDMARK_SCALE + 2 * WORDMARK_PAD,
)


def wordmark(fill):
    return word(fill, WORDMARK_SCALE, WORDMARK_PAD, WORDMARK_PAD - WORD_TOP * WORDMARK_SCALE)


# In the lockup, the h stands 80% of the tile's height and the word sits on the tile's bottom edge.
LOCKUP_SCALE = 0.8 * 240 / WORD_ASCENDER
LOCKUP_X = 248 + 52
LOCKUP_BASELINE = 128 + 0.4 * 240
LOCKUP_WIDTH = LOCKUP_X + (WORD_RIGHT - WORD_LEFT) * LOCKUP_SCALE + 8


def lockup(on_dark=False):
    if on_dark:
        return dark_tile(gid="tile-dark") + word(CITRON, LOCKUP_SCALE, LOCKUP_X, LOCKUP_BASELINE)
    return light_tile() + word(INK, LOCKUP_SCALE, LOCKUP_X, LOCKUP_BASELINE)


def svg(size, body, title="Huroo", view=None):
    w, h = size
    box = " ".join(f"{v:g}" for v in (view or (0, 0, w, h)))
    return (
        f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="{box}" width="{w:g}" height="{h:g}" '
        f'role="img" aria-labelledby="title"><title id="title">{title}</title>{body}</svg>\n'
    )


def icon_layer(d):
    """An Icon Composer layer: the 256 grid scaled onto the 1024 canvas, the mask about 84% of its width."""
    t = "translate(512 512) scale(4) translate(-128 -128)"
    return f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1024 1024" width="1024" height="1024"><g transform="{t}"><path fill="#000" d="{d}"/></g></svg>\n'


def srgb(hex_color, alpha=1):
    r, g, b = (int(hex_color[i : i + 2], 16) / 255 for i in (1, 3, 5))
    return f"srgb:{r:.5f},{g:.5f},{b:.5f},{alpha:.5f}"


def icon_json():
    """Icon Composer's description: a citron tile with the ink mask in glass, the pupils in front.
    In dark mode the tile goes to night and the mask to citron."""
    down = {"start": {"x": 0.5, "y": 0}, "stop": {"x": 0.5, "y": 1}}
    fills = [{"value": {"solid": srgb(INK)}}, {"appearance": "dark", "value": {"solid": srgb(CITRON)}}]
    group = lambda name, shadow: {
        "layers": [{"fill-specializations": fills, "glass": True, "image-name": f"{name}.svg", "name": name}],
        "shadow": {"kind": "neutral", "opacity": shadow},
        "translucency": {"enabled": False, "value": 0},
    }
    return {
        "fill-specializations": [
            {"value": {"linear-gradient": [srgb(CITRON), srgb(CITRON_DEEP)], "orientation": down}},
            {"appearance": "dark", "value": {"linear-gradient": [srgb(NIGHT_TOP), srgb(NIGHT_BOTTOM)], "orientation": down}},
        ],
        "groups": [group("pupils", 0.3), group("mask", 0.4)],
        "supported-platforms": {"squares": ["macOS"]},
    }


def write(path, data):
    path.parent.mkdir(parents=True, exist_ok=True)
    if isinstance(data, bytes):
        path.write_bytes(data)
    else:
        path.write_text(data)
    print(path.relative_to(ROOT))


def png(svg_text, size):
    return bytes(resvg_py.svg_to_bytes(svg_string=svg_text, width=size, height=size))


def ico(png_data, size):
    """A one-image .ico holding a PNG, which every current browser reads."""
    header = struct.pack("<HHH", 0, 1, 1)
    entry = struct.pack("<BBBBHHII", size % 256, size % 256, 0, 0, 1, 32, len(png_data), 6 + 16)
    return header + entry + png_data


def main():
    x, y, w, h = MASK_BOX
    pad = 8
    symbol_view = (x - pad, y - pad, w + 2 * pad, h + 2 * pad)
    symbol_size = symbol_view[2:]
    files = {
        "huroo-icon.svg": svg((256, 256), light_tile()),
        "huroo-icon-dark.svg": svg((256, 256), dark_tile()),
        "huroo-icon-small.svg": svg((256, 256), light_tile(scale=1.12, pupil_r=SMALL_PUPIL_R)),
        "huroo-symbol.svg": svg(symbol_size, symbol(INK), view=symbol_view),
        "huroo-symbol-black.svg": svg(symbol_size, symbol("#000"), view=symbol_view),
        "huroo-symbol-white.svg": svg(symbol_size, symbol("#fff"), view=symbol_view),
        "huroo-wordmark.svg": svg(WORDMARK_SIZE, wordmark(INK)),
        "huroo-wordmark-on-dark.svg": svg(WORDMARK_SIZE, wordmark(CITRON)),
        "huroo-logo.svg": svg((LOCKUP_WIDTH, 256), lockup()),
        "huroo-logo-on-dark.svg": svg((LOCKUP_WIDTH, 256), lockup(on_dark=True)),
    }
    for name, text in files.items():
        write(BRAND / name, text)

    for name in ("huroo-icon.svg", "huroo-logo.svg", "huroo-logo-on-dark.svg"):
        write(WEBSITE / "src/assets" / name, files[name])
    public = WEBSITE / "public"
    write(public / "favicon.svg", files["huroo-icon-small.svg"])
    write(public / "favicon.ico", ico(png(files["huroo-icon-small.svg"], 48), 48))
    write(public / "icon-192.png", png(files["huroo-icon.svg"], 192))
    write(public / "icon-512.png", png(files["huroo-icon.svg"], 512))
    # iOS rounds the corners itself; Android crops maskable icons to a circle 80% wide.
    write(public / "apple-touch-icon.png", png(svg((256, 256), full_bleed(0.92)), 180))
    write(public / "maskable-512.png", png(svg((256, 256), full_bleed(0.72)), 512))

    write(ICON / "Assets/mask.svg", icon_layer(mask()))
    write(ICON / "Assets/pupils.svg", icon_layer(pupils()))
    write(ICON / "icon.json", json.dumps(icon_json(), indent=2) + "\n")
    # The icon as macOS draws it, glass included, for the website, the README and press.
    developer = subprocess.run(["xcode-select", "-p"], capture_output=True, text=True).stdout.strip()
    ictool = Path(developer).parent / "Applications/Icon Composer.app/Contents/Executables/ictool"
    macos = BRAND / "huroo-icon-macos.png"
    subprocess.run(
        [ictool, ICON, "--export-image", "--output-file", macos, "--platform", "macOS", "--rendition", "Default",
         "--width", "1024", "--height", "1024", "--scale", "1"],
        check=True, capture_output=True,
    )
    print(macos.relative_to(ROOT))
    readme = ROOT / ".github/assets/icon.png"
    subprocess.run(["sips", "-z", "512", "512", macos, "--out", readme], check=True, capture_output=True)
    print(readme.relative_to(ROOT))


if __name__ == "__main__":
    main()
