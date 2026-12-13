#!/bin/sh
# Rebuilds geigerchain, geigerchain-nofp and geigerspin from the sources
# here, which are tinic/geiger's test programs (MIT, see LICENSE) at the
# commit named in ../README.md, with the flags its Makefile gives them.
# Needs m68k-amigaos-gcc (https://github.com/AmigaPorts/m68k-amigaos-gcc),
# which CC names if it is not on the PATH.
set -e
cd "$(dirname "$0")"
CC="${CC:-m68k-amigaos-gcc}"
CFLAGS="-m68000 -noixemul -Wall -Wextra"
# --gc-sections is required for correctness there, not size: without it an
# executable carrying a .debug_* hunk comes out with no HUNK_RELOC32.
LDFLAGS="-m68000 -noixemul -Wl,--gc-sections"
# The integer-only printf family, when this toolchain's libnix has it.
if printf '#include <stdio.h>\nint main(void){char b[4];return sniprintf(b,4,"x");}\n' |
    "$CC" -noixemul -Werror=implicit-function-declaration -x c - -o /dev/null 2>/dev/null; then
    CFLAGS="$CFLAGS -DGEIGER_HAVE_SNIPRINTF"
fi
# Frame pointers and no inlining: the chains are what is being tested; the
# -nofp build is the same chains without a frame pointer, as release builds are.
$CC $CFLAGS -O1 -fno-omit-frame-pointer -fno-inline -fno-optimize-sibling-calls -c geigerchain.c -o geigerchain.o
$CC $LDFLAGS -o geigerchain geigerchain.o
$CC $CFLAGS -O1 -fomit-frame-pointer -fno-inline -fno-optimize-sibling-calls -c geigerchain.c -o geigerchain-nofp.o
$CC $LDFLAGS -o geigerchain-nofp geigerchain-nofp.o
$CC $CFLAGS -Os -c geigerspin.c -o geigerspin_c.o
$CC -m68000 -c geigerspin.S -o geigerspin_s.o
$CC $LDFLAGS -o geigerspin geigerspin_c.o geigerspin_s.o
rm -f *.o
