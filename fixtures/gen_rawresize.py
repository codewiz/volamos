#!/usr/bin/env python3
"""Generates fixtures/rawresize: issue #488's raw input event fixture.
See fixtures/README.md; like its siblings this is the authoritative,
toolchain-free build (no vasm available -- see gen_echoargs.py).

What a full-screen program does to hear about a resized window, by hand:

1. SetMode(Input(), 1): raw input.
2. PutStr("CSI 12 {"): "set raw events", class 12 (`IECLASS_SIZEWINDOW`).
3. PutStr("READY\\n"): tells the test driver the guest is waiting.
4. Read(Input(), buf, 32), blocking, until the console reports an event.
   `rawresizelate` does `Delay(25)` (half a second) first, so that a
   resize sent on READY arrives before the guest is waiting for input.
5. The event must be the 18 bytes the console sends for a resized window
   (`CSI 12;0;0;0;0;0;0;0|`, what Kickstart 3.1 and 3.2 give, with an x and
   y that mean nothing): PutStr("RESIZED\\n") and exit 0, else
   PutStr("BAD\\n") and exit 10.

    python3 fixtures/gen_rawresize.py
"""

import pathlib
import sys

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
from amiga_asm import CodeBuilder, DataBuilder, build_hunk_executable  # noqa: E402

HERE = pathlib.Path(__file__).resolve().parent

LVO_OPENLIBRARY = -552
LVO_INPUT = -54
LVO_READ = -42
LVO_SETMODE = -426
LVO_PUTSTR = -948
LVO_DELAY = -198

A0, A1, A6 = 0, 1, 6
D0, D1, D2, D3, D5 = 0, 1, 2, 3, 5

# The report, as longwords: 9B "12;" "0;0;" "0;0;" "0;0;" then "0|".
REPORT = b"\x9b12;0;0;0;0;0;0;0|"
assert len(REPORT) == 18


def build_program(delay_ticks: int = 0) -> bytes:
    data = DataBuilder()
    data.cstr("dosname", "dos.library")
    data.raw("setevents", b"\x9b12{\0")  # CSI 12 {
    data.cstr("ready", "READY\n")
    data.cstr("resized", "RESIZED\n")
    data.cstr("bad", "BAD\n")
    data.zeros("buf", 32)

    c = CodeBuilder()
    c.label("start")
    c.move_l_abs4_to_a(A6)
    c.move_l_label_to_a(A1, "dosname")
    c.moveq(D0, 0)
    c.jsr_disp16_a(A6, LVO_OPENLIBRARY)
    c.move_l_d_to_a(A6, D0)  # A6 = dos.library

    c.jsr_disp16_a(A6, LVO_INPUT)
    c.move_l_d_to_d(D5, D0)  # D5 = Input()

    c.move_l_d_to_d(D1, D5)
    c.moveq(D2, 1)  # mode 1 = RAW:
    c.jsr_disp16_a(A6, LVO_SETMODE)

    c.move_l_label_to_d(D1, "setevents")
    c.jsr_disp16_a(A6, LVO_PUTSTR)
    c.move_l_label_to_d(D1, "ready")
    c.jsr_disp16_a(A6, LVO_PUTSTR)

    if delay_ticks:
        c.move_l_imm_to_d(D1, delay_ticks)
        c.jsr_disp16_a(A6, LVO_DELAY)

    # Read(Input(), buf, 32): returns when the console has an event.
    c.move_l_d_to_d(D1, D5)
    c.move_l_label_to_d(D2, "buf")
    c.moveq(D3, 32)
    c.jsr_disp16_a(A6, LVO_READ)
    c.cmpi_l_imm_to_d(D0, len(REPORT))
    c.branch(CodeBuilder.BNE, "mismatch")

    c.move_l_label_to_a(A0, "buf")
    for offset in range(0, 16, 4):
        c.move_l_disp_a_to_d(A0, offset, D1)
        c.cmpi_l_imm_to_d(D1, int.from_bytes(REPORT[offset : offset + 4], "big"))
        c.branch(CodeBuilder.BNE, "mismatch")
    c.clr_l_d(D1)
    c.move_w_disp_a_to_d(A0, 16, D1)
    c.cmpi_l_imm_to_d(D1, int.from_bytes(REPORT[16:18], "big"))
    c.branch(CodeBuilder.BNE, "mismatch")

    c.move_l_label_to_d(D1, "resized")
    c.jsr_disp16_a(A6, LVO_PUTSTR)
    c.moveq(D0, 0)
    c.rts()

    c.label("mismatch")
    c.move_l_label_to_d(D1, "bad")
    c.jsr_disp16_a(A6, LVO_PUTSTR)
    c.moveq(D0, 10)
    c.rts()

    return build_hunk_executable(c, data)


def main() -> None:
    for name, delay in (("rawresize", 0), ("rawresizelate", 25)):
        program = build_program(delay)
        (HERE / name).write_bytes(program)
        print(f"wrote {HERE / name} ({len(program)} bytes)")


if __name__ == "__main__":
    main()
