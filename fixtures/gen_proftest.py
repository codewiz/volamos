#!/usr/bin/env python3
"""Writes fixtures/proftest: a hunk executable with known call counts, for
`--profile` and `--coverage` (issue #456).

Hand-written at the byte level, like `gen_multihunk.py`, because what it is
for is the shape: a loop, nested calls, `HUNK_SYMBOL` names and a `LINE`
block, with every count worked out by hand. One code hunk:

    start:  moveq   #3,d2        ; proftest.s line 10
    loop:   bsr.w   func_a       ;   11
            subq.l  #1,d2        ;   12
            bne.s   loop         ;   13
            moveq   #0,d0        ;   14
            rts                  ;   15
    func_a: bsr.w   func_b       ;   20
            nop                  ;   21
            rts                  ;   22
    func_b: moveq   #1,d1        ;   30
            rts                  ;   31

It exits 0. 27 instructions run: `start` 12 (1 + 3 x 3 + 2), `func_a` 9
(3 calls x 3) and `func_b` 6 (3 calls x 2). `func_a`'s calls cost 5 each
all told (3 of its own and `func_b`'s 2), `func_b`'s 2. The test in
`crates/volamos/tests/profile_e2e.rs` checks those counts, and the lines
the `LINE` block names are what `--coverage` reports.

    python3 fixtures/gen_proftest.py
"""

import pathlib
import struct

HERE = pathlib.Path(__file__).resolve().parent

HUNK_HEADER, HUNK_CODE = 0x3F3, 0x3E9
HUNK_SYMBOL, HUNK_DEBUG, HUNK_END = 0x3F0, 0x3F1, 0x3F2


def u32(v):
    return struct.pack(">I", v & 0xFFFFFFFF)


def padded(text):
    raw = text.encode("latin-1")
    return raw + bytes(-len(raw) % 4)


def line_block(name, pairs):
    """HUNK_DEBUG with a LINE payload: base, 'LINE', name length in longwords,
    the name, and (line, offset) pairs."""
    body = u32(0) + b"LINE" + u32(len(padded(name)) // 4) + padded(name)
    for line, offset in pairs:
        body += u32(line) + u32(offset)
    return u32(HUNK_DEBUG) + u32(len(body) // 4) + body


def symbol_block(symbols):
    body = b""
    for name, value in symbols:
        body += u32(len(padded(name)) // 4) + padded(name) + u32(value)
    return u32(HUNK_SYMBOL) + body + u32(0)


# Offsets, with the displacement of each branch worked out from the offset
# of the opcode word + 2:
#   0  moveq #3,d2          7403
#   2  bsr.w func_a         6100 000A   (14 - 4)
#   6  subq.l #1,d2         5382
#   8  bne.s loop           66F8        (2 - 10 = -8)
#  10  moveq #0,d0          7000
#  12  rts                  4E75
#  14  bsr.w func_b         6100 0006   (22 - 16)     func_a
#  18  nop                  4E71
#  20  rts                  4E75
#  22  moveq #1,d1          7201                      func_b
#  24  rts                  4E75
code = (
    bytes.fromhex("7403")
    + bytes.fromhex("6100000A")
    + bytes.fromhex("5382")
    + bytes.fromhex("66F8")
    + bytes.fromhex("7000")
    + bytes.fromhex("4E75")
    + bytes.fromhex("61000006")
    + bytes.fromhex("4E71")
    + bytes.fromhex("4E75")
    + bytes.fromhex("7201")
    + bytes.fromhex("4E75")
)
assert len(code) == 26, len(code)
code += bytes(-len(code) % 4)

SOURCE = "WORK:proftest.s"
lines = [
    (10, 0),
    (11, 2),
    (12, 6),
    (13, 8),
    (14, 10),
    (15, 12),
    (20, 14),
    (21, 18),
    (22, 20),
    (30, 22),
    (31, 24),
]

out = u32(HUNK_HEADER) + u32(0) + u32(1) + u32(0) + u32(0)
out += u32(len(code) // 4)
out += u32(HUNK_CODE) + u32(len(code) // 4) + code
out += symbol_block([("start", 0), ("func_a", 14), ("func_b", 22)])
out += line_block(SOURCE, lines)
out += u32(HUNK_END)

(HERE / "proftest").write_bytes(out)
print(f"fixtures/proftest: {len(out)} bytes")
