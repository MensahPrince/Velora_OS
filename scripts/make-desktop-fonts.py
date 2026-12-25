#!/usr/bin/env python3
"""Make the desktop's fonts, font/sans-*.ttf and font/mono-*.ttf, from GNOME's
Adwaita Sans and Adwaita Mono (Fedora: adwaita-sans-fonts, adwaita-mono-fonts).
Only the scripts Velocity can draw letter by letter are kept, one weight per
file, and nothing but the outlines and widths.

    scripts/make-desktop-fonts.py        (needs python3-fonttools)
"""
from pathlib import Path

from fontTools.subset import Options, Subsetter
from fontTools.ttLib import TTFont
from fontTools.varLib.instancer import instantiateVariableFont

HERE = Path(__file__).resolve().parent.parent / "font"
FROM = Path("/usr/share/fonts")
# Latin, Greek and Cyrillic, and signs: dashes, quotes, arrows, mathematics.
KEPT = [*range(0x20, 0x7F), *range(0xA0, 0x250), *range(0x370, 0x530), *range(0x1E00, 0x1F00),
        *range(0x2010, 0x2060), *range(0x20A0, 0x20C0), *range(0x2100, 0x2400), *range(0x25A0, 0x2800), 0xFFFD]
WANTED = [
    ("sans-regular", "adwaita-sans-fonts/AdwaitaSans-Regular.ttf", {"wght": 400, "opsz": 14}),
    ("sans-semibold", "adwaita-sans-fonts/AdwaitaSans-Regular.ttf", {"wght": 600, "opsz": 14}),
    ("mono-regular", "adwaita-mono-fonts/AdwaitaMono-Regular.ttf", None),
    ("mono-bold", "adwaita-mono-fonts/AdwaitaMono-Bold.ttf", None),
]

for name, source, axes in WANTED:
    font = TTFont(FROM / source)
    if axes:
        font = instantiateVariableFont(font, axes)
    options = Options(hinting=False, layout_features=[], notdef_outline=True, name_IDs=[0, 1, 2, 13, 14])
    options.drop_tables += ["GPOS", "GSUB", "GDEF", "STAT", "DSIG", "OS/2", "post", "gasp", "prep", "meta", "MVAR"]
    subsetter = Subsetter(options)
    subsetter.populate(unicodes=KEPT)
    subsetter.subset(font)
    # (Velocity reads the plain table of characters.)
    font["cmap"].tables = [table for table in font["cmap"].tables if table.format == 4][:1]
    place = HERE / f"{name}.ttf"
    font.save(place)
    advance = font["hmtx"]["a"][0]
    print(f"{place.name}: {place.stat().st_size} bytes, {len(font.getGlyphOrder())} glyphs, 'a' {advance}/{font['head'].unitsPerEm}, "
          f"up {font['hhea'].ascent} down {font['hhea'].descent}, tables {' '.join(font.keys())}")
