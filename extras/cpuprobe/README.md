# cpuprobe

A program that records how the CPU it runs on behaves, one line per test, so a real Amiga's
answers and volamos's (`--cpu ...`) can be diffed (issue #668). It is built for the plain 68000 and
is meant for any Amiga with Kickstart 2.0 or later.

**Status: not yet run on real hardware.** It runs to the end under volamos for every `--cpu`, and
that is all the tests check; the trap catcher's assumptions about exec (the exception number
pushed on the CPU's frame, supervisor mode, the frame sizes by format) come from the RKRM and
have not been confirmed on a machine. A first real result is what this needs.

## Running it on a real Amiga

Copy `cpuprobe` over, and from a Shell:

```
cpuprobe >RAM:result.txt
```

then send `result.txt` in (an issue or a PR adding it under `results/`), with what the machine is:
the model, the accelerator and its CPU and clock, the Kickstart version, and whether the CPU
library (`68040.library`, `68060.library`) and SetPatch ran. Boot as you normally do for what a
program sees; boot without the CPU library to see the chip itself. The two differ for the
instructions the library emulates, and the file says nothing about which you did, so please say.
Exec itself may also answer before the probe sees anything: Kickstart is believed to emulate
`move sr,<ea>` in its privilege-violation handler on a 68010 and later, so that line can read `ok`
on real hardware whatever the chip does, and the 68040 and 68060 libraries may take `movep`,
`cmp2`, `pack` and the 32-bit multiply and divide as well. `bkpt` starts a breakpoint
acknowledge cycle on a 68010 and later, whose result depends on the accelerator and the chipset.

It writes no vector, no control register and nothing outside its own buffers, and restores
`tc_TrapCode` when it ends. It runs in user mode.

## Reading the result

```
cpuprobe 1
exec 40.68
attnflags 0003
frames format-word
move.w ccr,d0   ok d0=00000004 d1=00000000
movec cacr,d0   trap vector=8 sr=0004 pc=code+0 format=0 voffset=020
divu.w d1,d0 (d1=0)   trap vector=5 sr=0004 pc=code+6 format=2 voffset=014 addr=code+4
```

Each test is a few raw instruction words, so the result does not depend on what the assembler knew
of the CPU. An instruction the CPU lacks is run anyway: the trap is the answer. `ok` lines show
D0 and D1 after the test; `trap` lines show the exception number exec pushed, then the frame the
CPU pushed: the status register, the program counter as an offset from the test's code, and on a
68010 or later the format and vector offset. Addresses are shown relative to the code or the scratch
buffer where the frame's layout is known (a 68000 bus or address error, a 68010 format 8 frame, a
format 2 frame), so two machines print the same text; any other format is printed as raw words, which hold absolute
addresses and so differ between machines. The tab between a test's name and its
result is a real tab.

Flag bits the CPU manuals call undefined after a test are masked out of the SR in a frame, since
two correct implementations need not agree on them: N, Z and V after a divide by zero (C is
always cleared, so it is shown), N and Z after a signed divide overflows, Z, V and C after `chk`,
and N and V after `chk2`. `undef_sr` in the test table says which.

`attnflags` is what exec says about the CPU. It is printed, not trusted: the tests are what
identify the CPU.

## Comparing

```
./diff_results.py hardware.txt volamos.txt
```

prints the headers that differ and each test whose line differs, and exits 1 if any test does.
To get the volamos side for a CPU:

```
volamos --cpu 68040 cpuprobe > volamos-68040.txt
```

To produce results the same way on the emulators, `emulators/run_copperline.sh` and
`emulators/run_amiberry.sh` boot a host directory whose Startup-Sequence runs the probe and copy the
file to `results/`. The files already there, and what they showed, are in
[`results/README.md`](results/README.md): they are emulators, not hardware.

You can also name an output file instead of redirecting: `cpuprobe RAM:result.txt`.
A complete file ends with a `# done` line, which the emulator scripts wait for (files in
`results/` made before it was added lack it).

### Serial output, for a machine that may crash

The results are printed once every test has run, so a test that hangs or crashes the machine (a
real 68060 may do either) loses them all. Run `cpuprobe -s` to also send each result to the serial
port straight after its test:

```
cpuprobe -s RAM:result.txt       # 9600 baud, 8N1
cpuprobe -s19200 RAM:result.txt  # or name the speed
```

Capture the other end with a terminal program or `cat /dev/ttyUSB0 > serial.txt`. Each test is
announced first as `# running NAME`, so if the machine dies the last such line names the test that
did it; the result lines are the same as in the file, and `diff_results.py` ignores lines starting
with `#`. The serial port is written through Paula's registers directly, not through
`serial.device`, so it works on a machine with a crashing test and cannot be disturbed by one, but
it takes the port over and changes its speed: do not use it if something else is using the port.
Under an emulator, Copperline's `--serial stdout` shows it.

## Building

```
./build.sh                       # needs m68k-amigaos-gcc
```

The binary is committed so that someone with a real Amiga can run it without a toolchain.

## What it tests

60 tests, in the order of the table in `cpuprobe.c`:

- **Which instructions exist:** the ones that arrived with the 68010 (`move from ccr`, `bkpt`,
  `rtd`, `movec`, `moves`), the 68020 (`extb`, bit fields, 32-bit `mulu`/`divu`, `cmp2`/`chk2`,
  `pack`, `cas`/`cas2`, `trapcc`), the 68040 (`move16`, `cpusha`) and the 68881/68882/68040/68060
  FPU, each run so that an absent instruction shows as the exception the CPU takes.
- **The exception frames** of the common faults: illegal instruction, divide by zero, `chk`,
  `chk2`, `trapv`, `trapcc`, `trap`, privilege violation, Line-F, and the address error from a
  `jmp` to an odd address, which gives a different frame on every CPU family.
- **FPU results**, with every FPU exception disabled: the FPSR condition codes and accrued
  exceptions, FPIAR, and the result as a 12-byte extended number (`x=`), for arithmetic, compares,
  rounding, the constant ROM and the transcendentals. The FPU's state is cleared afterwards.
  A machine without an FPU shows a Line-F trap on each.

## What is not here yet

Still to come (see #668): the register reads that need supervisor mode (VBR, CACR, PCR and the
MMU registers, which need `Supervisor()` and a catcher that resumes inside it), a single-step
trace frame, tests with FPU exceptions enabled (they need to know exec routes vectors 48-63 to the
task's trap code, so the first thing to find out on real hardware is whether it does), packed
decimal and denormal operands (which a bare 68040 or 68060 leaves to its library), a section on
instruction timing, and a Kickstart-replacement build for questions that need a machine nothing has
touched. Adding a test is a few words of raw instruction and a line in the table; add its mnemonic and
words to `check_encodings.py`, which checks the words against the toolchain's assembler.
