#!/bin/sh
# Builds cpuprobe for AmigaOS 2.0+ with Bebbo's m68k-amigaos-gcc. It runs on every CPU from the
# 68000 up, so it is built for the plain 68000. The binary is committed, so that someone with a
# real Amiga can run it without a toolchain.
set -e
cd "$(dirname "$0")"
export PATH=/opt/m68k-amigaos-gcc-16.2/bin:$PATH
m68k-amigaos-gcc -noixemul -O1 -m68000 -o cpuprobe cpuprobe.c probe_asm.S
