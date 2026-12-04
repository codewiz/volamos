#!/usr/bin/env python3
"""Generates fixtures/datetest: writes the guest's clock to stdout as raw
big-endian longwords, for `--date` / `SOURCE_DATE_EPOCH` (issue #454).

In order, 28 bytes:

1. `DateStamp()` -- `ds_Days`, `ds_Minute`, `ds_Tick` (12 bytes).
2. `Delay(5)` (100 ms), then `DateStamp()` again (12 bytes).
3. `ReadBattClock()` from `battclock.resource` (4 bytes, seconds since
   1978-01-01).

With the clock frozen the two stamps are equal, whatever the delay; with
`--date-advance` the second is later. Run directly to (re)write
fixtures/datetest:

    python3 fixtures/gen_datetest.py
"""

import pathlib
import sys

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
from amiga_asm import CodeBuilder, DataBuilder, build_hunk_executable  # noqa: E402

HERE = pathlib.Path(__file__).resolve().parent
OUT_PATH = HERE / "datetest"

# LVOs used (see crates/volamos-core/src/lvos/{dos,exec}.rs):
LVO_WRITE = -48
LVO_OUTPUT = -60
LVO_DATESTAMP = -192
LVO_DELAY = -198
LVO_OPENRESOURCE = -498
LVO_OPENLIBRARY = -552
LVO_READBATTCLOCK = -12

A2, A6 = 2, 6
D0, D1, D2, D3, D7 = 0, 1, 2, 3, 7
RESULT_SIZE = 28


def build_program() -> bytes:
    data = DataBuilder()
    data.cstr("dosname", "dos.library")
    data.cstr("battname", "battclock.resource")
    # The strings above leave the offset odd; `buf` holds longwords.
    data.align4()
    data.zeros("buf", RESULT_SIZE)

    code = CodeBuilder()
    code.label("start")
    code.move_l_abs4_to_a(A6)  # A6 = AbsExecBase
    code.move_l_label_to_a(1, "dosname")
    code.moveq(D0, 0)
    code.jsr_disp16_a(A6, LVO_OPENLIBRARY)
    code.move_l_d_to_d(D7, D0)  # D7 = dos.library base

    # battclock.resource's base, kept in A2 for the end.
    code.move_l_label_to_a(1, "battname")
    code.jsr_disp16_a(A6, LVO_OPENRESOURCE)
    code.move_l_d_to_a(2, D0)  # A2 = battclock base

    code.move_l_d_to_a(A6, D7)  # A6 = dos.library
    code.move_l_label_to_d(D1, "buf")
    code.jsr_disp16_a(A6, LVO_DATESTAMP)
    code.moveq(D1, 5)
    code.jsr_disp16_a(A6, LVO_DELAY)
    code.move_l_label_to_d(D1, "buf", 12)
    code.jsr_disp16_a(A6, LVO_DATESTAMP)

    # ReadBattClock: base in A6, result in D0.
    code.move_l_a_to_a(3, A6)  # A3 = dos.library, to restore
    code.move_l_a_to_a(A6, 2)
    code.jsr_disp16_a(A6, LVO_READBATTCLOCK)
    code.move_l_a_to_a(A6, 3)
    code.move_l_label_to_a(2, "buf")
    code.move_l_d_to_disp_a(2, 24, D0)

    code.jsr_disp16_a(A6, LVO_OUTPUT)
    code.move_l_d_to_d(D1, D0)
    code.move_l_label_to_d(D2, "buf")
    code.moveq(D3, RESULT_SIZE)
    code.jsr_disp16_a(A6, LVO_WRITE)
    code.moveq(D0, 0)
    code.rts()

    return build_hunk_executable(code, data)


def main() -> None:
    program = build_program()
    OUT_PATH.write_bytes(program)
    print(f"wrote {OUT_PATH} ({len(program)} bytes)")


if __name__ == "__main__":
    main()
