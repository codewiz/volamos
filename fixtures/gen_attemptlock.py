#!/usr/bin/env python3
"""Generates fixtures/attemptlock: `AttemptLockDosList` (issue #538).

bebboscp (an SSH copy client) calls `AttemptLockDosList(LDF_READ |
LDF_VOLUMES | LDF_DEVICES | LDF_ASSIGNS)` then `NextDosEntry`, which volamos
did not implement (the guest jumped into the unregistered jump table and
stopped as an unknown call). This calls it the same way:

1. `list = AttemptLockDosList(LDF_ALL | LDF_READ)` (NDK 3.2 `dos/dosextens.h`:
   LDF_DEVICES 2, LDF_VOLUMES 4, LDF_ASSIGNS 8, LDF_READ 1): the list is not
   busy, so the result must not be NULL.
2. `NextDosEntry(list, LDF_VOLUMES)` and `UnLockDosList(flags)`, as a
   caller does to finish the walk.

Exit code 0 if the lock succeeded, 1 if it returned NULL.

Run directly to (re)write fixtures/attemptlock:

    python3 fixtures/gen_attemptlock.py
"""

import pathlib
import sys

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
from amiga_asm import CodeBuilder, DataBuilder, build_hunk_executable  # noqa: E402

HERE = pathlib.Path(__file__).resolve().parent
OUT_PATH = HERE / "attemptlock"

LVO_OPENLIBRARY = -552
LVO_UNLOCKDOSLIST = -660
LVO_ATTEMPTLOCKDOSLIST = -666
LVO_NEXTDOSENTRY = -690

LDF_READ = 1
LDF_DEVICES = 2
LDF_VOLUMES = 4
LDF_ASSIGNS = 8
FLAGS = LDF_READ | LDF_DEVICES | LDF_VOLUMES | LDF_ASSIGNS

A6 = 6
D0, D1, D2, D6, D7 = 0, 1, 2, 6, 7


def build_program() -> bytes:
    data = DataBuilder()
    data.cstr("dosname", "dos.library")

    code = CodeBuilder()
    code.label("start")
    code.moveq(D6, 0)
    code.move_l_abs4_to_a(A6)
    code.move_l_label_to_a(1, "dosname")
    code.moveq(D0, 0)
    code.jsr_disp16_a(A6, LVO_OPENLIBRARY)
    code.move_l_d_to_a(A6, D0)

    code.moveq(D1, FLAGS)
    code.jsr_disp16_a(A6, LVO_ATTEMPTLOCKDOSLIST)
    code.move_l_d_to_d(D7, D0)
    code.tst_l_d(D7)
    code.branch(CodeBuilder.BNE, "locked")
    code.moveq(D6, 1)
    code.label("locked")

    code.move_l_d_to_d(D1, D7)
    code.moveq(D2, LDF_VOLUMES)
    code.jsr_disp16_a(A6, LVO_NEXTDOSENTRY)
    code.moveq(D1, FLAGS)
    code.jsr_disp16_a(A6, LVO_UNLOCKDOSLIST)

    code.move_l_d_to_d(D0, D6)
    code.rts()
    return build_hunk_executable(code, data)


def main() -> None:
    program = build_program()
    OUT_PATH.write_bytes(program)
    print(f"wrote {OUT_PATH} ({len(program)} bytes)")


if __name__ == "__main__":
    main()
