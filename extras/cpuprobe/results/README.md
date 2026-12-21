# Reference results from emulators

`cpuprobe` result files from two emulators, for diffing against a real machine's file and against
`volamos --cpu X` (`../diff_results.py`). **None of these is hardware.** Copperline and volamos
share one CPU core, so they agree by construction; Amiberry has its own (UAE-derived) core, which
makes it the independent one. Where the emulators disagree, a real Amiga is what settles it.

| file | emulator and setup |
| --- | --- |
| `copperline-a500-000.txt` | Copperline 1.4.0, A500, 68000, Kickstart 40.72 |
| `copperline-a600-010.txt` | Copperline 1.4.0, A600, 68010, Kickstart 40.72 |
| `copperline-a1200-020.txt` | Copperline 1.4.0, A1200, 68020, Kickstart 3.1 40.68 |
| `copperline-a4000-030.txt`, `-030fpu` | Copperline 1.4.0, A4000, 68030 (and with a 68882), Kickstart 3.1 40.68 |
| `copperline-a4000-040.txt`, `-060.txt` | Copperline 1.4.0, A4000, 68040 and 68060 (on-die FPU), Kickstart 3.1 40.68 |
| `amiberry-a500-000.txt`, `-a500-010` | Amiberry 8.5.0, A500 template, 68000 and 68010, Kickstart 40.72 |
| `amiberry-a1200-020.txt`, `-030` | Amiberry 8.5.0, A1200 template, 68020 and 68030, Kickstart 3.1 40.68 |
| `amiberry-a4000-040.txt`, `-060.txt` | Amiberry 8.5.0, A4000 template, 68040 and 68060, Kickstart 3.1 40.68 |

Made by `../emulators/run_copperline.sh` and `../emulators/run_amiberry.sh`, which boot a host
directory whose Startup-Sequence runs the probe; both leave every setting but the CPU and the
Kickstart at the emulator's default. All are with exec as it comes from the ROM, before SetPatch
and with no CPU library, so a 68040 or 68060 shows what the chip does and not what
`68040.library` makes of it.

## What the comparison showed (probe version 1, 60 tests)

- **68000: no differences** between Amiberry and Copperline, address-error frame included.
- **68010: 3 tests.** The program counter stacked in the format 8 frame of an address error is
  `code+0` (the faulting instruction) in Copperline and `code+2` in Amiberry. The tests are the two
  odd-address reads and the odd `jmp`.
- **68020 and 68030: 1 test, the `jmp` to an odd address.** The long bus-fault frame (format B)
  has a different stacked PC (`scratch+1`, the odd target, against `code+2`), special status word
  (`5002` against `0062`), and place for the address: Copperline and volamos put it in the stage B
  address at offset `$24` and leave the data fault address zero, Amiberry does the reverse.
- **68040, 20 tests: the odd `jmp` (PC `scratch+1` against `code+2`) and 19 FPU rows.** Amiberry's
  68040 runs `fsin`, `fint`, `fmovecr` and the rest natively, where the real chip leaves them to
  the FPU support package and takes a Line-F exception (vector 11), as Copperline and volamos do.
  Its results also look like a host double: the low mantissa bits of an extended result are zero
  (`fmovecr` pi is `c90fdaa2.2168c000`, not `...2168c235`), and `1/0` and a NaN compare give wrong
  values. Its FPU options were left at the template's defaults, so this may be a setting; it is
  not what a 68040 does.
- **68060, 31 tests: 8 integer rows and 23 FPU rows.** Both emulators start a bare 68060 with the
  FPU unusable (`attnflags 000f`), so every FPU row takes a Line-F trap in both; they differ only
  in the stacked PC and the words of the format 4 frame. The integer rows are the instructions a
  68060 leaves to its support package: Copperline takes the unimplemented-integer exception
  (vector 61) for `cmp2`, `movep`, `chk2`, 64-bit `mulu.l` and `divs.l`, `cas` on an odd address
  and `cas2`, where Amiberry runs them natively (for `chk2`, to the ordinary bound-violation trap,
  vector 6). The odd `jmp` differs as on the 040.
- **volamos and the 68060:** `volamos --cpu 68060` reports `attnflags 00ff` and runs the FPU
  natively, as if `68060.library` had run, where a bare Copperline 68060 has the FPU disabled, so
  the two differ on the FPU rows and on the integer rows the library would emulate.
- **Undefined flags** are masked in the printed SR, since the emulators disagree on them and the
  manuals leave them open: N, Z and V after a divide by zero (C is always cleared, so it is shown),
  N and Z after a signed divide overflows, Z, V and C after `chk`, and N and V after `chk2`.
