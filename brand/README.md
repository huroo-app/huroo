# Huroo's logo

A ferret's face is a bandit mask: Huroo's mark is that mask, black on a citron tile, its two eyes looking to the right, toward what you are looking for. In the wordmark, the pupils come back in the two o's.

`uv run --with resvg-py python brand/make.py` draws every file here and the app icon (`Apps/macOS/Huroo.icon`, Icon Composer's format) from the same geometry: change the drawing there, never in the SVGs. It also exports `huroo-icon-macos.png`, the icon as macOS draws it, glass included, with Xcode's `ictool` (and the README's copy, `.github/assets/icon.png`), copies the logo, the icon and the favicon into `website/`, and renders the website's PNG icons (`favicon.ico`, `icon-192.png`, `icon-512.png`, `apple-touch-icon.png`, `maskable-512.png`). Only `website/public/og.png` is made by hand, from the logo and `huroo-icon-macos.png`: redo it when the logo changes.

The wordmark is "huroo" in [Bricolage Grotesque](https://github.com/ateliertriay/bricolage) ExtraBold (SIL Open Font License), outlined once into `wordmark.path`, so no file needs the font. The website uses the same font for its headings, self-hosted with its licence in `website/public/fonts/`: wght 600 to 800, opsz 24 to 96, Latin only, cut from the variable font with fonttools' `instancer` and `pyftsubset --flavor=woff2`.

## Files

| File | Use |
|---|---|
| `huroo-logo.svg` | Icon and wordmark side by side: the default, on light backgrounds |
| `huroo-logo-on-dark.svg` | The same on dark backgrounds: the citron tile and a paper wordmark |
| `huroo-icon.svg` | The icon outside macOS: web, social avatars, documents |
| `huroo-icon-small.svg` | Bigger pupils, for 32 px and below (favicons) |
| `huroo-symbol.svg` | The mask without the tile, in ink |
| `huroo-symbol-black.svg`, `-white.svg` | One colour, for print, stamps and photos |
| `huroo-wordmark.svg` | The name alone, in ink, when the icon already shows nearby |
| `huroo-wordmark-on-dark.svg` | The name alone in citron, on dark backgrounds |
| `huroo-icon-macos.png` | The macOS icon at 1024 px, for the website and press |

## Colours

| Name | Hex | Use |
|---|---|---|
| Citron | `#D9F24A` | The tile, and the one accent: what was found, the main button |
| Citron deep | `#C6E236` | The bottom of the tile's gradient |
| Ink | `#121212` | The mask, the wordmark, text, text on citron |
| Night | `#262626` to `#101010` | The app icon's tile in the Dark icon style of System Settings, where the mask turns citron |
| Paper | `#FAFAF5` | Light backgrounds, the wordmark on dark ones |

## Rules

- Clear space around the logo: the height of the mask on every side.
- Smallest sizes: the icon at 16 px (use `huroo-icon-small.svg` up to 32 px), the logo at 24 px high.
- The pupils always look right, and always sit in the eye holes; in the wordmark, only the two o's have them.
- The tile is citron everywhere, on light and dark backgrounds alike; only the app icon turns night, in the Dark icon style.
- Citron goes behind ink, or ink behind citron: never citron text on white or paper, it can't be read.
- Don't stretch, rotate, outline or shadow the mark, and don't retype the wordmark: use the files.
