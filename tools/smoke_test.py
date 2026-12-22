#!/usr/bin/env python3
"""Runs a built volamos binary on the machine it is for, and checks that it
works: its version, the fixture corpus of `compare_vamos.py`, and a long loop,
each with and without `--jit`. The loop is timed, because a JIT that cannot
work on the host falls back to the interpreter and still gives the right
answer. On macOS the code signature, the oldest macOS the file runs on and the
libraries it links are checked too.

The release builds every platform's binary on one Linux runner
(`.github/workflows/binaries.yml`), so this is the first time each is run.
It tests the file that is published, not a separate build of the same
source, and it needs nothing but Python and this repository. The unit and
end-to-end tests are `cargo test`'s and run in `ci.yml`; what can go wrong
here is the build and the platform: linking, code signing, executable
memory for the JIT, paths.

## Usage

    python3 tools/smoke_test.py --volamos PATH [--version X.Y.Z]

Exits non-zero if anything differs from what is expected.
"""

from __future__ import annotations

import argparse
import struct
import subprocess
import sys
import tempfile
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from compare_vamos import CORPUS, FIXTURES, normalize  # noqa: E402

# fixture name -> (stdout, exit code). `compare_vamos.py` checks these
# answers against another implementation; here they are only repeated.
EXPECTED = {
    "echoargs": ("foo bar \n", 0),
    "filetest": ("hello from filetest\n", 0),
    "dirtest": ("Beta.txt\nalpha.txt\ngamma\nsub", 0),
    "exectest": ("exec ok\n", 0),
    "systest": ("sys arg \nafter system\n", 42),
    "runcmdtest": ("run cmdafter runcommand\n", 43),
}

# Counts D0 up to LOOPS and returns its low 7 bits.
LOOPS = 20_000_042
HOT_LOOP = [
    0x7000,  # MOVEQ #0,D0
    0x223C, LOOPS >> 16, LOOPS & 0xFFFF,  # MOVE.L #LOOPS,D1
    0x5280,  # ADDQ.L #1,D0
    0x5381,  # SUBQ.L #1,D1
    0x66FA,  # BNE.S *-4
    0x0280, 0x0000, 0x007F,  # ANDI.L #$7F,D0
    0x4E75,  # RTS
    0x4E71,  # NOP, to a whole longword
]  # fmt: skip
HOT_LOOP_RESULT = LOOPS & 0x7F
# How many times faster than the interpreter `--jit` must run it. Measured at
# 28 on an M-series Mac; a JIT that is not compiling measures 1.
JIT_SPEEDUP = 3

# MACOSX_DEPLOYMENT_TARGET in binaries.yml: the oldest arm64 macOS, and what
# rustc and Apple's linker record by default.
MACOS_MINIMUM = "11.0"


def write_hot_loop(path: Path) -> None:
    """`HOT_LOOP` as an executable of one code hunk."""
    longs = len(HOT_LOOP) // 2
    header = struct.pack(">8L", 0x3F3, 0, 1, 0, 0, longs, 0x3E9, longs)
    code = struct.pack(f">{len(HOT_LOOP)}H", *HOT_LOOP)
    path.write_bytes(header + code + struct.pack(">L", 0x3F2))


def run(command: list[str]) -> tuple[str, int]:
    """Runs `command`; its stderr goes straight to this script's, since a
    loader error or a panic message is what a failure here needs."""
    result = subprocess.run(command, stdout=subprocess.PIPE, text=True, timeout=60)
    return result.stdout, result.returncode


def macos_file_facts(binary: str) -> tuple[bool, str | None, list[str]]:
    """Whether the signature verifies, the minimum macOS version, and any
    library linked from outside the system's own."""
    signed = subprocess.run(["codesign", "--verify", binary], timeout=60).returncode == 0
    build, _ = run(["vtool", "-show-build", binary])
    minimum = next((line.split()[1] for line in build.splitlines() if "minos" in line), None)
    libraries, _ = run(["otool", "-L", binary])
    paths = [line.split()[0] for line in libraries.splitlines()[1:] if line.strip()]
    return signed, minimum, [path for path in paths if not path.startswith("/usr/lib/")]


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--volamos", required=True, help="path to the binary to test")
    parser.add_argument("--version", help="the version it must report")
    args = parser.parse_args()

    binary = str(Path(args.volamos).resolve())
    failures = 0

    def check(name: str, action, expected) -> None:
        nonlocal failures
        # A binary that cannot be started, or hangs, is one failure in the
        # list and not the end of it.
        try:
            got = action()
        except (OSError, subprocess.SubprocessError, UnicodeDecodeError) as error:
            got = error
        if got == expected:
            print(f"PASS  {name}")
        else:
            failures += 1
            print(f"FAIL  {name}\n    expected: {expected!r}\n    got:      {got!r}")

    if args.version:
        check(
            "--version", lambda: run([binary, "--version"]), (f"volamos {args.version}\n", 0)
        )
    if sys.platform == "darwin":
        check("macOS file", lambda: macos_file_facts(binary), (True, MACOS_MINIMUM, []))

    seconds = {}
    for mode in ("--no-jit", "--jit"):
        command = [binary, "--no-config", mode]
        for fixture, guest_args, setup in CORPUS:
            with tempfile.TemporaryDirectory(prefix=f"smoke-{fixture}-") as tmp:
                volume = ["-V", f"TEST:{setup(Path(tmp))}"] if setup else []

                def run_fixture():
                    stdout, code = run([*command, *volume, str(FIXTURES / fixture), *guest_args])
                    return normalize(fixture, stdout), code

                check(f"{fixture} {mode}", run_fixture, EXPECTED[fixture])
        with tempfile.TemporaryDirectory(prefix="smoke-hotloop-") as tmp:
            program = Path(tmp) / "hotloop"
            write_hot_loop(program)
            start = time.monotonic()
            check(f"hot loop {mode}", lambda: run([*command, str(program)]), ("", HOT_LOOP_RESULT))
            seconds[mode] = time.monotonic() - start

    speedup = seconds["--no-jit"] / seconds["--jit"]
    check(
        f"--jit runs the hot loop at least {JIT_SPEEDUP} times faster (measured: {speedup:.1f})",
        lambda: speedup >= JIT_SPEEDUP,
        True,
    )

    if failures:
        print(f"\n{failures} failure(s)", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
