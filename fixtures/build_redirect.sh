#!/bin/sh
# Rebuilds fixtures/redirchild and fixtures/sysredir with m68k-amigaos-gcc
# (https://github.com/AmigaPorts/m68k-amigaos-gcc), which CC names if it is
# not on the PATH.
set -e
cd "$(dirname "$0")"
"${CC:-m68k-amigaos-gcc}" -O1 -m68000 -mcrt=nix20 -o redirchild redirchild.c
"${CC:-m68k-amigaos-gcc}" -O1 -m68000 -mcrt=nix20 -o sysredir sysredir.c
