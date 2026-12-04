#!/usr/bin/env python3
"""Generates fixtures/exalltest: `ExAll()` with an `eac_MatchFunc` hook
(issue #522).

Scans the directory `d` of the volume `TEST:` (type `ED_TYPE`, a 256-byte buffer) with a hook that keeps
a file and drops a directory, and drops any entry whose name starts with
`b`. It prints the names kept, one per line, then `calls=N` with the number
of times the hook was called (a single digit). For a `d` holding
`a.txt`, `b.dat`, `c.txt` and a directory `sub`:

    a.txt
    c.txt
    calls=4

The hook is called as the `dos.library/ExAll` autodoc has it, `BOOL =
MatchFunc(hook, data, typeptr)` in `A0`/`A1`/`A2` (NDK 3.2): `A1` is the
filled-in `ExAllData`, and `A2` points at a longword holding the type. It
rejects every entry if `*A2` is not `ED_TYPE`, so a wrong convention shows
as an empty listing and `calls=4` anyway. Exit 0.

Hardware-verified: the same output (the two names in hash order if the
ROM lists that way) on real Kickstart 3.1 (40.63, A1200 profile, 68020,
via Copperline), with `TEST:` a copperhf OFS directory mount -- the ROM's
own filesystem handler -- and the program's output redirected to a live
`OUT:` mount. Copperline's own `[[filesys]]` host-directory handler does
not call the hook, and real FFS did not cope with a tiny buffer, which is
why the buffer is 256 bytes.

Run directly to (re)write fixtures/exalltest:

    python3 fixtures/gen_exalltest.py
"""

import pathlib
import sys

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
from amiga_asm import CodeBuilder, DataBuilder, build_hunk_executable  # noqa: E402

HERE = pathlib.Path(__file__).resolve().parent
OUT_PATH = HERE / "exalltest"

# LVOs used (see crates/volamos-core/src/lvos/{dos,exec}.rs):
LVO_LOCK = -84
LVO_UNLOCK = -90
LVO_PUTSTR = -948
LVO_ALLOCDOSOBJECT = -228
LVO_FREEDOSOBJECT = -234
LVO_EXALL = -432
LVO_OPENLIBRARY = -552

ACCESS_READ = -2  # SHARED_LOCK
DOS_EXALLCONTROL = 1
ED_TYPE = 2
ST_FILE = 0xFFFFFFFD  # -3
BUF_SIZE = 256  # room for the whole directory: real FFS loops on a tiny buffer

EAC_ENTRIES = 0
EAC_MATCHFUNC = 12
ED_NEXT = 0
ED_NAME = 4
ED_TYPE_OFF = 8
H_ENTRY = 8

A0, A1, A2, A3, A4, A5, A6 = 0, 1, 2, 3, 4, 5, 6
D0, D1, D2, D3, D4, D5, D6, D7 = 0, 1, 2, 3, 4, 5, 6, 7


def build_program() -> bytes:
    data = DataBuilder()
    # Longword data first (the hunk is longword-aligned, the strings after
    # it are not).
    data.zeros("hook", 20)  # struct Hook: MinNode, h_Entry, h_SubEntry, h_Data
    data.zeros("calls", 4)
    data.zeros("buf", BUF_SIZE)
    data.cstr("dosname", "dos.library")
    data.cstr("volname", "TEST:d")
    data.cstr("nl", "\n")
    data.cstr("msg", "calls=0\n")

    code = CodeBuilder()
    code.label("start")
    code.move_l_abs4_to_a(A6)  # A6 = AbsExecBase
    code.move_l_label_to_a(A1, "dosname")
    code.moveq(D0, 0)
    code.jsr_disp16_a(A6, LVO_OPENLIBRARY)
    code.move_l_d_to_a(A6, D0)  # A6 = dos.library

    code.move_l_label_to_d(D1, "volname")
    code.move_l_imm_to_d(D2, ACCESS_READ)
    code.jsr_disp16_a(A6, LVO_LOCK)
    code.move_l_d_to_a(A4, D0)  # A4 = the lock (a BPTR, kept as is)

    code.moveq(D1, DOS_EXALLCONTROL)
    code.moveq(D2, 0)
    code.jsr_disp16_a(A6, LVO_ALLOCDOSOBJECT)
    code.move_l_d_to_a(A3, D0)  # A3 = struct ExAllControl

    # hook.h_Entry = the code below; eac_MatchFunc = &hook
    code.move_l_label_to_a(A0, "hook", H_ENTRY)
    code.move_l_codelabel_to_ind_a(A0, "matchfunc")
    code.move_l_label_to_d(D0, "hook")
    code.move_l_d_to_disp_a(A3, EAC_MATCHFUNC, D0)

    code.label("scan")
    code.move_l_a_to_d(D1, A4)
    code.move_l_label_to_d(D2, "buf")
    code.move_l_imm_to_d(D3, BUF_SIZE)
    code.moveq(D4, ED_TYPE)
    code.move_l_a_to_d(D5, A3)
    code.jsr_disp16_a(A6, LVO_EXALL)
    code.move_l_d_to_d(D6, D0)  # D6 = "more"

    # Print the names of the entries this call kept.
    code.move_l_label_to_a(A5, "buf")
    code.move_l_disp_a_to_d(A3, EAC_ENTRIES, D7)
    code.label("names")
    code.tst_l_d(D7)
    code.branch(CodeBuilder.BEQ, "named")
    code.move_l_disp_a_to_d(A5, ED_NAME, D1)
    code.jsr_disp16_a(A6, LVO_PUTSTR)
    code.move_l_label_to_d(D1, "nl")
    code.jsr_disp16_a(A6, LVO_PUTSTR)
    code.move_l_disp_a_to_d(A5, ED_NEXT, D0)
    code.move_l_d_to_a(A5, D0)
    code.subq_l_imm_d(D7, 1)
    code.branch(CodeBuilder.BRA, "names")
    code.label("named")
    code.tst_l_d(D6)
    code.branch(CodeBuilder.BNE, "scan")

    # "calls=" digit: the low word of `calls` plus '0'.
    code.move_l_label_to_a(A0, "calls")
    code.move_w_disp_a_to_d(A0, 2, D0)
    code.move_l_imm_to_d(D1, ord("0"))
    code.add_l_d_to_d(D0, D1)
    code.move_l_label_to_a(A1, "msg", 6)
    code.move_b_d_to_postinc(A1, D0)
    code.move_l_label_to_d(D1, "msg")
    code.jsr_disp16_a(A6, LVO_PUTSTR)

    code.moveq(D1, DOS_EXALLCONTROL)
    code.move_l_a_to_d(D2, A3)
    code.jsr_disp16_a(A6, LVO_FREEDOSOBJECT)
    code.move_l_a_to_d(D1, A4)
    code.jsr_disp16_a(A6, LVO_UNLOCK)
    code.moveq(D0, 0)
    code.rts()

    # BOOL MatchFunc(hook A0, data A1, typeptr A2): count the call, keep a
    # file whose name does not start with 'b'.
    code.label("matchfunc")
    code.move_l_label_to_a(A0, "calls")
    code.addq_w_disp_a(A0, 2, 1)
    code.move_l_disp_a_to_d(A2, 0, D1)
    code.cmpi_l_imm_to_d(D1, ED_TYPE)
    code.branch(CodeBuilder.BNE, "reject")
    code.move_l_disp_a_to_d(A1, ED_TYPE_OFF, D1)
    code.cmpi_l_imm_to_d(D1, ST_FILE)
    code.branch(CodeBuilder.BNE, "reject")
    code.move_l_disp_a_to_d(A1, ED_NAME, D0)
    code.move_l_d_to_a(A0, D0)
    code.move_b_disp_a_to_d(A0, 0, D1)
    code.cmpi_b_imm_to_d(D1, ord("b"))
    code.branch(CodeBuilder.BEQ, "reject")
    code.moveq(D0, -1)
    code.rts()
    code.label("reject")
    code.moveq(D0, 0)
    code.rts()

    return build_hunk_executable(code, data)


def main() -> None:
    program = build_program()
    OUT_PATH.write_bytes(program)
    print(f"wrote {OUT_PATH} ({len(program)} bytes)")


if __name__ == "__main__":
    main()
