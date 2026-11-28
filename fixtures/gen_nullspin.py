#!/usr/bin/env python3
"""Generates fixtures/nullspin: `looper` with one NULL-pointer write
first, for issue #453's test that a run-limit stop's exit code (97) wins
over the sanitizer's (99) when the run did trip the sanitizer
(`crates/volamos/tests/run_limits_e2e.rs`).

Program flow: `CLR.W $0.W` (a word write to address 0, which
`--sanitize-lowmem` reports), then an infinite `bra` back to itself,
with no library calls at all.

Run directly to (re)write fixtures/nullspin:

    python3 fixtures/gen_nullspin.py
"""

import pathlib
import sys

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
from amiga_asm import CodeBuilder, build_single_hunk_executable  # noqa: E402

HERE = pathlib.Path(__file__).resolve().parent
OUT_PATH = HERE / "nullspin"


def build_program() -> bytes:
    code = CodeBuilder()
    code.word(0x4278)  # CLR.W (xxx).W
    code.word(0x0000)  # ...$0000
    code.label("spin")
    code.branch(CodeBuilder.BRA, "spin")
    return build_single_hunk_executable(code)


def main() -> None:
    OUT_PATH.write_bytes(build_program())
    print(f"wrote {OUT_PATH} ({OUT_PATH.stat().st_size} bytes)")


if __name__ == "__main__":
    main()
