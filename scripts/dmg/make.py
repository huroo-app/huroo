"""Draws the DMG window's background: an arrow from the app to Applications, and a line saying so.

Run from the repo root: uv run --with resvg-py python scripts/dmg/make.py
Writes background.png (640x400) and background@2x.png next to this file. The arrow's ends sit
above the icon centers of settings.py, (160, 140) and (480, 140).
"""

from pathlib import Path

import resvg_py

HERE = Path(__file__).resolve().parent
NAME = "Huroo"
WIDTH, HEIGHT = 640, 400

PAPER = "#F3F4F6"
INK = "#3E4146"
CAPTION = "#5F636A"

# An arc from (240, 135) to (400, 135), peaking at y 101, and its head pointing down to the right.
ARROW = "M240 135A111.1 111.1 0 0 1 400 135"
HEAD = "M397.5 120L400 135L385 131"


def background():
    return f"""<svg xmlns="http://www.w3.org/2000/svg" width="{WIDTH}" height="{HEIGHT}" viewBox="0 0 {WIDTH} {HEIGHT}">
<rect width="{WIDTH}" height="{HEIGHT}" fill="{PAPER}"/>
<g fill="none" stroke="{INK}" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round">
<path d="{ARROW}"/><path d="{HEAD}"/>
</g>
<text x="{WIDTH / 2:g}" y="261" text-anchor="middle" font-family="Helvetica Neue" font-size="15" fill="{CAPTION}">Drag {NAME} to Applications</text>
</svg>"""


def main():
    svg = background()
    for suffix, scale in (("", 1), ("@2x", 2)):
        path = HERE / f"background{suffix}.png"
        path.write_bytes(bytes(resvg_py.svg_to_bytes(svg_string=svg, width=WIDTH * scale, height=HEIGHT * scale)))
        print(path.relative_to(HERE.parent.parent))


if __name__ == "__main__":
    main()
