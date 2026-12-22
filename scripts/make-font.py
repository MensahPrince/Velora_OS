#!/usr/bin/env python3
"""Turn a BDF font into the form src/framebuffer.rs reads.

    scripts/make-font.py spleen-8x16.bdf font/spleen-8x16.font

The fonts in font/ are Spleen 2.3.0 (https://github.com/fcambus/spleen, BSD
licence, font/LICENSE), its 8x16 and 12x24 sizes.

All numbers are 16 bits, little-endian: the width and height of a character,
how many there are, the code point of each in order, and then each one's rows
from the top, with the leftmost pixel in the highest bit.
"""
import struct, sys

width = height = left = bottom = 0
glyphs = {}
code = rows = None
for line in open(sys.argv[1]):
    word, *rest = line.split() or [""]
    if word == "FONTBOUNDINGBOX":
        width, height, left, bottom = map(int, rest)
    elif word == "ENCODING":
        code = int(rest[0])
    elif word == "BBX":
        assert list(map(int, rest)) == [width, height, left, bottom], f"U+{code:04X} isn't a full cell"
    elif word == "BITMAP":
        rows = []
    elif word == "ENDCHAR":
        assert len(rows) == height
        if 0x20 <= code <= 0xFFFF:
            glyphs[code] = rows
        rows = None
    elif rows is not None:
        rows.append(int(word, 16) << (16 - 4 * len(word)))
codes = sorted(glyphs)
assert codes[:95] == list(range(0x20, 0x7F)), "ASCII has to be there, first"
numbers = [width, height, len(codes), *codes] + [row for c in codes for row in glyphs[c]]
open(sys.argv[2], "wb").write(struct.pack(f"<{len(numbers)}H", *numbers))
print(f"{sys.argv[2]}: {len(codes)} characters, {2 * len(numbers)} bytes")
