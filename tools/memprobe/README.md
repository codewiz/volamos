# memprobe

A small C program that times 32-bit reads and writes in every region of RAM
exec knows about (issues #580, #581) and prints nanoseconds per access, so
that `--mem-wait` has real figures to use. Run it on a real Amiga and send the
output in; [Memory timing figures](../../userdocs/Memory-Timing.md) says how
and what happens to it.

```sh
./build.sh                       # needs m68k-amigaos-gcc
```

or compile `memprobe.c` on the Amiga with SAS/C or a native gcc: it uses only
`exec`, `timer.device` and `stdio`, and runs on any CPU from the 68000 up.

For each region it reads and writes a 64 KiB block with a stride of 4 bytes
and of 16 bytes, takes the cost of the loop itself off, and prints

```
region=1 name="chip memory" class="chip" lower=... upper=... attr=0703 pri=-10
  r4=... r16=... w4=... w16=... wb16=...   (ns per access)
```

The program runs in user mode under the normal OS, so it measures each region
as the system has mapped it (chip RAM cache-inhibited by the 68040 and 68060
libraries, fast RAM copyback), which is the cost a program pays. Boot normally
with `SetPatch` and the CPU library, and look at the `icache=`/`dcache=` line:
with the data cache off the cached regions look uncached.

`./memprobe` builds into this directory and is not committed (see
`.gitignore`). Under volamos it runs, but the times are the host's and say
nothing; it is meant for real hardware. On Copperline it runs as a check that
the program works, and the numbers are Copperline's.
