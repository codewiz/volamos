#!/bin/sh
# Rebuilds the gdbdemo fixture from gdbdemo.c with m68k-amigaos-gcc
# (https://github.com/AmigaPorts/m68k-amigaos-gcc), which CC names if it is
# not on the PATH. Built in this directory, so that the debug information
# names the source file without a path.
set -e
cd "$(dirname "$0")"
"${CC:-m68k-amigaos-gcc}" -g -O0 -m68000 -mcrt=nix20 -o gdbdemo gdbdemo.c
