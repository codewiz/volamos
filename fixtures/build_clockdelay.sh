#!/bin/sh
# Rebuilds the clockdelay fixture from clockdelay.c with m68k-amigaos-gcc
# (https://github.com/AmigaPorts/m68k-amigaos-gcc), which CC names if it is
# not on the PATH.
set -e
cd "$(dirname "$0")"
"${CC:-m68k-amigaos-gcc}" -O1 -m68020 -mcrt=nix20 -o clockdelay clockdelay.c
