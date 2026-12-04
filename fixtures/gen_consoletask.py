#!/usr/bin/env python3
"""Generates fixtures/consoletask: the console-task calls clib2's Workbench
startup makes (issue #345), with every result checked.

clib2's `library/stdio_file_init.c` opens its console window, calls
`SetConsoleTask(window->fh_Type)`, opens `CONSOLE:` for stdout (the console
of `pr_ConsoleTask`: a second handle on the same window), and at exit calls
`SetConsoleTask()` again with the old port. This does the same:

1. `old = GetConsoleTask()`.
2. A round trip with a sentinel (a value the console never has, so a call
   that ignores or fakes its argument is caught): `SetConsoleTask(sentinel)`
   must return `old`, `GetConsoleTask()` must then return `sentinel`,
   `SetConsoleTask(old)` must return `sentinel`, and `GetConsoleTask()`
   must be `old` again. Nothing opens `CONSOLE:` while the sentinel is
   set: real DOS sends that open's packet to `pr_ConsoleTask`.
3. clib2's own sequence: `Open("CON:0/0/200/100/test/AUTO")` must succeed,
   `SetConsoleTask(its fh_Type)` must return `old`, `Open("CONSOLE:")` and
   `Write` "console ok\n" to it, then `SetConsoleTask(old)` must return the
   window's port and `GetConsoleTask()` must be `old`.

Exit code: the number of checks that failed (0), and `console ok` on
stdout.

Hardware-verified: exit code 0 on real Kickstart 3.1 (A1200 profile, 68020, via
Copperline), started from the Startup-Sequence with the boot Shell's `CON:` as
the console (the console output goes to the window, so the exit code is what
the run shows).

Run directly to (re)write fixtures/consoletask:

    python3 fixtures/gen_consoletask.py
"""

import pathlib
import sys

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
from amiga_asm import CodeBuilder, DataBuilder, build_hunk_executable  # noqa: E402

HERE = pathlib.Path(__file__).resolve().parent
OUT_PATH = HERE / "consoletask"

# LVOs used (see crates/volamos-core/src/lvos/{dos,exec}.rs):
LVO_OPEN = -30
LVO_WRITE = -48
LVO_OPENLIBRARY = -552
LVO_GETCONSOLETASK = -510
LVO_SETCONSOLETASK = -516

MODE_NEWFILE = 1006
FH_TYPE = 8  # struct FileHandle: fh_Link, fh_Interact, fh_Type

A6 = 6
D0, D1, D2, D3, D4, D5, D6, D7 = 0, 1, 2, 3, 4, 5, 6, 7


def check_equal(code: CodeBuilder, a: int, b: int, tag: str) -> None:
    """D6 += 1 unless Da == Db (clobbers D1 and Da)."""
    code.sub_l_d_from_d(a, b)
    code.tst_l_d(a)
    code.branch(CodeBuilder.BEQ, tag)
    code.moveq(D1, 1)
    code.add_l_d_to_d(D6, D1)
    code.label(tag)


def build_program() -> bytes:
    data = DataBuilder()
    data.cstr("dosname", "dos.library")
    data.cstr("conname", "CON:0/0/200/100/test/AUTO")
    data.cstr("console", "CONSOLE:")
    data.cstr("msg", "console ok\n")

    code = CodeBuilder()
    code.label("start")
    code.moveq(D6, 0)  # failures
    code.move_l_abs4_to_a(A6)
    code.move_l_label_to_a(1, "dosname")
    code.moveq(D0, 0)
    code.jsr_disp16_a(A6, LVO_OPENLIBRARY)
    code.move_l_d_to_a(A6, D0)

    code.jsr_disp16_a(A6, LVO_GETCONSOLETASK)
    code.move_l_d_to_d(D7, D0)  # D7 = old console task

    # 2. The sentinel round trip.
    code.move_l_label_to_d(D5, "msg")  # D5 = the sentinel port
    code.move_l_d_to_d(D1, D5)
    code.jsr_disp16_a(A6, LVO_SETCONSOLETASK)
    code.move_l_d_to_d(D3, D7)
    check_equal(code, D0, D3, "c1")  # returned the old one
    code.jsr_disp16_a(A6, LVO_GETCONSOLETASK)
    code.move_l_d_to_d(D3, D5)
    check_equal(code, D0, D3, "c2")  # and Get sees the new one
    code.move_l_d_to_d(D1, D7)
    code.jsr_disp16_a(A6, LVO_SETCONSOLETASK)
    code.move_l_d_to_d(D3, D5)
    check_equal(code, D0, D3, "c3")  # returned the sentinel
    code.jsr_disp16_a(A6, LVO_GETCONSOLETASK)
    code.move_l_d_to_d(D3, D7)
    check_equal(code, D0, D3, "c4")  # and the old one is back

    # 3. clib2's sequence, with the window's own port.
    code.move_l_label_to_d(D1, "conname")
    code.move_l_imm_to_d(D2, MODE_NEWFILE)
    code.jsr_disp16_a(A6, LVO_OPEN)
    code.tst_l_d(D0)
    code.branch(CodeBuilder.BNE, "opened")
    code.moveq(D1, 1)
    code.add_l_d_to_d(D6, D1)
    code.label("opened")
    code.add_l_d_to_d(D0, D0)
    code.add_l_d_to_d(D0, D0)  # BPTR -> address
    code.move_l_d_to_a(1, D0)
    code.move_l_disp_a_to_d(1, FH_TYPE, D5)  # D5 = the window's fh_Type

    code.move_l_d_to_d(D1, D5)
    code.jsr_disp16_a(A6, LVO_SETCONSOLETASK)
    code.move_l_d_to_d(D3, D7)
    check_equal(code, D0, D3, "c5")  # returned the old one

    code.move_l_label_to_d(D1, "console")
    code.move_l_imm_to_d(D2, MODE_NEWFILE)
    code.jsr_disp16_a(A6, LVO_OPEN)
    code.move_l_d_to_d(D1, D0)
    code.move_l_label_to_d(D2, "msg")
    code.moveq(D3, 11)
    code.jsr_disp16_a(A6, LVO_WRITE)

    code.move_l_d_to_d(D1, D7)
    code.jsr_disp16_a(A6, LVO_SETCONSOLETASK)
    code.move_l_d_to_d(D3, D5)
    check_equal(code, D0, D3, "c6")  # returned the window's port
    code.jsr_disp16_a(A6, LVO_GETCONSOLETASK)
    code.move_l_d_to_d(D3, D7)
    check_equal(code, D0, D3, "c7")  # and the old one is back

    code.move_l_d_to_d(D0, D6)
    code.rts()
    return build_hunk_executable(code, data)


def main() -> None:
    program = build_program()
    OUT_PATH.write_bytes(program)
    print(f"wrote {OUT_PATH} ({len(program)} bytes)")


if __name__ == "__main__":
    main()
