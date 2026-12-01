#!/usr/bin/env python3
"""Writes fixtures/multihunk: an AmigaOS hunk executable with two code hunks.

Hand-written at the byte level, with no assembler, because what it is for is
the *shape*: debug information for more than the first code hunk, which is
what `--gdbserver` gives gdb (see `debugelf.rs`). Each hunk has a `LINE`
block naming `WORK:multihunk.s` and a `HUNK_SYMBOL`:

    hunk 0, `main`:    jsr helper (a RELOC32 to hunk 1); moveq #0,d0; rts
    hunk 1, `helper`:  moveq #7,d0; addq.l #1,d0; moveq #0,d0; rts

It exits 0. `fixtures/multihunk.s` has the lines the blocks name.

    python3 fixtures/gen_multihunk.py
"""

import pathlib
import struct

HERE = pathlib.Path(__file__).resolve().parent

HUNK_HEADER, HUNK_CODE = 0x3F3, 0x3E9
HUNK_RELOC32, HUNK_SYMBOL, HUNK_DEBUG, HUNK_END = 0x3EC, 0x3F0, 0x3F1, 0x3F2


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


# Hunk 0: jsr helper.l (4EB9 + the address of hunk 1, by reloc); moveq #0,d0; rts.
code0 = bytes.fromhex("4EB9") + u32(0) + bytes.fromhex("7000" "4E75")
code0 += bytes(-len(code0) % 4)
# Hunk 1: moveq #7,d0; addq.l #1,d0; moveq #0,d0; rts.
code1 = bytes.fromhex("7007" "5280" "7000" "4E75")

SOURCE = "WORK:multihunk.s"

out = u32(HUNK_HEADER) + u32(0) + u32(2) + u32(0) + u32(1)
out += u32(len(code0) // 4) + u32(len(code1) // 4)

out += u32(HUNK_CODE) + u32(len(code0) // 4) + code0
# RELOC32: one offset (2: the address after the opcode) to hunk 1.
out += u32(HUNK_RELOC32) + u32(1) + u32(1) + u32(2) + u32(0)
out += symbol_block([("main", 0)])
out += line_block(SOURCE, [(12, 0), (13, 6), (14, 8)])
out += u32(HUNK_END)

out += u32(HUNK_CODE) + u32(len(code1) // 4) + code1
out += symbol_block([("helper", 0)])
out += line_block(SOURCE, [(28, 0), (29, 2), (30, 4), (31, 6)])
out += u32(HUNK_END)

(HERE / "multihunk").write_bytes(out)
print(f"fixtures/multihunk: {len(out)} bytes")
