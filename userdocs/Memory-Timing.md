# Memory timing figures

[`--mem-wait`](CLI-Reference.md#-mem-wait-spec) charges what memory costs on
a real Amiga, so it needs figures for that memory. This page says where the
built-in ones come from, which of them are measured and which are not, and
how to send in measurements of your own machine, which is the most useful
thing anyone with a real Amiga can do for it.

## Where the presets come from

Memory on a bus costs the same time whatever the CPU's clock is, so its
figures are in nanoseconds, and volamos turns them into CPU clocks at
[`--clock-mhz`](CLI-Reference.md#-clock-mhz-n). RAM on a CPU card is
synchronous with the CPU, so its figures are in clocks and don't change with
`--clock-mhz`.

| Preset | Read | Write | Per | Source |
| --- | ---: | ---: | --- | --- |
| `a3640` | 1304 ns | 368 ns | 16-byte line | measured: A4000 motherboard RAM, 25 MHz A3640 (68040) |
| `zorro3` | 2132 ns | 524 ns | 16-byte line | measured: Zorro III RAM, same machine |
| `chip` | 3416 ns | 856 ns | 16-byte line | measured: chip RAM, same machine, **cacheable** |
| `b1260` | 15.8 clocks | 12.75 clocks | 16-byte line | measured: CPU-card RAM, 50 MHz Blizzard 1260 (68060) in an A1200: 316 ns and 255 ns |
| `bfg9060` | 13.15 clocks | 9.1 clocks | 16-byte line (read), one store (write) | measured: CPU-card RAM, 50 MHz BFG9060 (68060) in an A4000: 263 ns and 182 ns |
| `a4000-030-chip` | 1134 ns | 568 ns | one access | measured: chip RAM, 25 MHz 68030 board in an A4000 |
| `b1260-chip` | 855 ns | 680 ns | one access | measured: chip RAM, 50 MHz Blizzard 1260 in an A1200 |
| `a3640-chip-est` | 1422 ns | 856 ns | one access | **estimate** (read), measured (write): chip RAM through a 68040/68060 card |

The A4000 figures are from Copperline's `timing-test/accelprobe.asm`, run on
real A4000s by its author (two byte-identical captures from the A3640, two
from the BFG9060, one from the 68030 board). That
probe times a longword read or write every 16 bytes over a block of RAM, so a
read in a cached region is one line fill. It ran with the MMU off, which on a
68040 or 68060 means cacheable write-through.

The two `b1260` presets are from [`memprobe`](#measuring-your-own-machine),
run by paraj on an A1200 with the caches on and chip RAM cache-inhibited by
the CPU library
([issue #581](https://github.com/sidick/volamos/issues/581)). Its write
figure is a dirty line's write-back (`wb16`), which is what `--mem-wait`
charges on a 68060. The two cards' line fills, 316 ns and 263 ns, fit a third
68060 card that has been measured, a TF4060 in an A3000 at 15 clocks (300 ns).

### Chip RAM is not a line fill

Real chip RAM is cache-inhibited: the custom chips write it by DMA, so
`68040.library` and `68060.library` map it that way. An access to it is one
bus access, with no line to share, so what a program pays is per access. The
`chip` preset above is the cost of a line fill over the 68040 card's bridge,
which is a different number, so it is only right for the model that bills
chip RAM through the cache (the default, without a class). To cost chip RAM
as chip RAM, use a per-access figure with the `chip=` class (the
per-access presets are for chip RAM only: nothing has been measured for slow
RAM, so give `slow=` a figure of your own):

```sh
volamos --cpu 68040 --clock-mhz 25 --mem-wait a3640,chip=a3640-chip-est ./bench
```

### The estimate

Nobody has measured one cache-inhibited chip *read* on a 68040 or 68060 card
in an A4000 (`b1260-chip` is from an A1200, which has no such bridge), so
`a3640-chip-est` builds its read figure from two measurements that were made:

- the 68030 board in the same A4000 reads one chip longword in **1134 ns**,
  with no bridge in the way;
- the 68040 card's bridge adds **288 ns** to a store (856 ns against the
  030's 568 ns), and the 68060 card's is the same within 1%.

Adding the bridge's extra time to the 030's read gives **1422 ns**. Its write
figure, 856 ns, is not an estimate: a write-through store is one bus write.

That is a guess that the bridge costs a read what it costs a write. The
range around it is a judgement, not an error bar: one access can't cost more
than the 3416 ns it takes to fill a whole line over the same bridge, and the
low end, 1134 ns, assumes the bridge doesn't make a read quicker than the
030's direct slot does. Treat a run that depends on chip reads accordingly,
and prefer your own measurement if you have a machine.

## Measuring your own machine

You need a real Amiga (or one of the accurate FPGA or emulated machines, with
the caveat below), Kickstart 2.0 or later, and the `memprobe` program in
[`tools/memprobe`](https://github.com/sidick/volamos/tree/main/tools/memprobe).
It times 32-bit reads and writes over a 64 KiB block in **every region exec
knows about** (chip, slow, Zorro II and III fast, motherboard, CPU-card RAM),
takes the loop's own cost off, and prints nanoseconds per access.

1. **Get it.** Build it with `tools/memprobe/build.sh` (needs
   `m68k-amigaos-gcc`) or compile `memprobe.c` with SAS/C or a native gcc:
   it uses only `exec`, `timer.device` and `stdio`. Copy it to the Amiga.
2. **Boot normally.** The numbers depend on how the CPU libraries map memory,
   so boot the way you really use the machine: your normal
   `Startup-Sequence`, with `SetPatch` and the 68040/68060 library installed.
   The program prints `icache=on dcache=on` when the caches are on; a run with
   them off measures the wrong thing, so tell it apart in your report.
3. **Quiet the machine.** Run from a CLI with nothing else going on: no disk
   or network activity, no demo in the background. Use your normal display
   mode, because chip RAM is shared with the display DMA and that is part of
   what a program pays.
4. **Run it three times** and keep the output of each:
   `memprobe >RAM:run1.txt`. The three should agree within a few percent; if
   one doesn't, something was happening in it.
5. **Send it in.** Open an issue with
   [the memory timing form](https://github.com/sidick/volamos/issues/new?template=memory-timing.yml)
   and paste the three outputs. Say what the program can't know: the CPU's
   clock in MHz, the model and any accelerator or RAM boards, and which
   `.library` or `SetPatch` version is in use.

### Reading the output

```
region=1 name="chip memory" class="chip" lower=00000420 upper=00200000 attr=0703 pri=-10
  r4=1420 r16=1418 w4=861 w16=856 wb16=0   (ns per access)
```

- **`r4` and `r16` close together, `w4` and `w16` close together:** the region
  is cache-inhibited, as chip and slow RAM are. `r4` and `w4` are one bus
  access: the figures for `chip=` and `slow=`.
- **`r16` far above `r4`:** a cached region (fast RAM on a 68030, 68040 or
  68060). `r16` is a line fill, the same kind of figure as the `a3640`
  preset; `wb16` is what writing a dirty line back costs.

Use your figures straight away, no waiting for a release:

```sh
volamos --cpu 68040 --clock-mhz 25 \
    --mem-wait 1304ns,368ns,chip=1420ns/860ns,z3=2132ns/524ns ./bench
```

The cost of all memory and the `fast=`, `accel=` and `z3=` figures are per
line (`r16` and `wb16`); `chip=` and `slow=` are per access (`r4` and `w4`).
Nanoseconds are converted at `--clock-mhz`, which is right for memory on the
motherboard or a Zorro card and for chip RAM. RAM on a CPU card is
synchronous with the CPU, so its cost in clocks is fixed: give that as clocks
instead (nanoseconds times the card's MHz, divided by 1000).

### What happens to a report

A measurement from a machine nobody has probed becomes a preset, named for
the machine, with its provenance in this page like the ones above. One that
disagrees with a measured figure here is as useful as one that adds a
machine, because it says which figure was a property of the board and which
of the setup.

### Limits of the probe

- **It is a guest program.** It measures what a user-mode program pays under
  the OS, which is what `--mem-wait` models, and not the raw bus.
- **An emulator's numbers are the emulator's.** Copperline, WinUAE and the
  like model memory timing to some degree, so a report from one is worth
  sending, labelled as the emulator it came from; it is a first estimate, not
  a measurement of silicon, and a figure from real hardware replaces it.
  Copperline is calibrated against real A4000 captures, and is tick-exact for
  chip RAM on the 68030 board, but its own notes list where it is not: it
  bills all fast RAM at the CPU clock, and the chip bridge of a 68040/68060
  card is about three times too fast. `memprobe` on Copperline's A4000 with a
  68040 reads chip RAM in about 610 ns and writes it in about 325 ns, against
  856 ns for a store on the real A3640, so for those regions the emulator's
  figures sit below the hardware's, and that is why `a3640-chip-est` is built
  from the real captures and not from it.
- **Chip RAM depends on the display.** It is shared with video DMA, so
  expect it to vary with screen mode and depth. A plain Workbench screen in
  the mode you normally use is the useful number.
- **It times reads and writes of longwords.** Byte and word accesses, and
  the 68060's store buffer, are not separated out.

## Known gaps

- The copyback write figure ([#584](https://github.com/sidick/volamos/issues/584)): `accelprobe` measured stores as write-through
  (MMU off), so `a3640`'s 368 ns and `bfg9060`'s 9.1 clocks are the cost of
  one store. `--mem-wait` charges that figure for a dirty line's write-back
  on a 68040 or 68060, which is a burst of four longwords, so writes come
  out too cheap. `memprobe`'s `wb16` measures the write-back under the real
  mapping: `b1260` uses it, and the A4000 cards still need a run.
- No figures for a 68040 or 68060 in an A4000 reading chip RAM
  cache-inhibited, for slow (trapdoor) RAM on any CPU, or for the 68030 reading Zorro III or
  motherboard RAM a line at a time.
