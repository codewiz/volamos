# CLI Reference

```
volamos [-v|--verbose] [-s|--snoop] [-V NAME:hostdir]... [-a NAME:target[+target...]]...
        [--read-only NAME]... [--no-sidecars NAME]... [--path DIR]... [--var NAME=VALUE]... [--term-escapes auto|on|off] [--term-charset auto|on|off]
        [--key HOSTKEY=AMIGAKEY]...
        [--cwd AMIGAPATH] [--auto-assign HOSTDIR] [--defaults|--no-defaults]
        [--volumes-dir HOSTDIR] [--stack SIZE] [--ram SIZE] [--chip SIZE] [--fast SIZE]
        [--slow SIZE] [--accel SIZE] [--z3 SIZE] [--cpu MODEL]
        [--fpu|--no-fpu] [--fpsp] [--cpu-library FILE] [--timeout SECONDS]
        [--max-instructions N] [--date WHEN [--date-advance]] [--jit|--no-jit] [--clock-mhz N] [--sanitize]
        [--sanitize-uninit] [--sanitize-lowmem] [--sanitize-wild]
        [--sanitize-ignore-pc ADDR] [--dirty-heap] [--uae-debug]
        [--emu68-debug] [--stack-report] [--report-json FILE]
        [--profile FILE] [--coverage FILE] [--geiger-profile FILE [--geiger-rate HZ]]
        [--gdbserver [ADDR:]PORT [--gdbserver-nowait]] [--net[=host|loopback]]
        [--workbench] [--shell] [--config FILE|--no-config]
        <program> [args...]
volamos --completions bash|elvish|fish|powershell|zsh
volamos --man-page
```

`volamos --help` prints this same reference from the binary itself, and
`volamos --version` prints the version (`--version` only — `-V` is
`--volume`, as it always has been). A value-taking flag accepts both
spellings: `--stack 256K` and `--stack=256K` are equivalent.

Everything before `<program>` is a volamos flag; `<program>` is a host
path to an AmigaOS hunk executable; everything after it is passed
through verbatim as the *guest* program's own command-line arguments
(`A0`/`D0`, the real AmigaOS startup convention) — a guest program that
parses its own arguments (e.g. via `ReadArgs`) reads them from there,
unaffected by anything volamos itself understood before `<program>`.

A token before `<program>` that looks like a flag but isn't one is an
error (with a did-you-mean suggestion), not silently treated as the
program path. A program file whose name genuinely starts with `-` is
still expressible as `./-foo`, or as `-- -foo` (`--` ends flag parsing;
the next token is `<program>` no matter what it looks like).

Every flag below can also be given a default value in `~/.volamos`/
`.volamos` instead of retyping it every run — see
[Configuration Files](Configuration.md). `--config` and `--no-config`
choose which of those files are read.

## Exit codes

volamos propagates the **guest program's own exit code** on a normal
run — whatever it returned in `D0` at `rts`, same as running it on a
real Amiga would produce as its process return code — `1` from a
guest reaches your shell as `1`. A process status is one byte, so a
return code above 255 (or negative) is reduced to its low byte, except
that a non-zero code whose low byte is zero (256, 512, …) becomes `255`
rather than reading as success.

A program that calls `ColdReboot` ends the run with status **`0`**, as a
reset would end everything on a real machine (the call never returns): every
task stops, output is flushed and files are closed as for any exit, and one
line on stderr (`volamos: ColdReboot called, stopping as a reset would`) says
why. [`--report-json`](#-report-json-file) records it as `outcome.reason`
`cold_reboot`. The capture vectors a program may have set for a reset
(`ColdCapture`, `CoolCapture`, `WarmCapture`) are not run.

volamos produces its own exit code only when the guest never ran to
its own `rts`:

- **`2`** — a command-line parse error (an unknown or malformed flag, a
  bad `-V`/`-a` value, a missing `<program>`), the conventional
  usage-error code.
- **`97`** — [`--timeout` or `--max-instructions`](#-timeout-seconds-max-instructions-n)
  stopped the run before the program finished.
- **`98`** — the command line parsed, but volamos couldn't carry the
  run through: the program path couldn't be read, didn't parse as a
  valid hunk executable, a config file was malformed, or the run died
  inside the runtime (an unimplemented library call, a stack overflow,
  an invalid instruction), or [`--cpu-library`](#-cpu-library-file)'s
  library could not be opened.

In every one of those cases volamos prints a `volamos: …` diagnostic to
stderr naming exactly what went wrong before exiting. `--help` and
`--version` exit `0`.

`98` exists so that a test harness can tell "volamos failed" apart from
"the guest ran fine and returned a failure status". Both used to be `1`,
which meant a program deliberately returning `1` was indistinguishable
from a crash, and test programs had to avoid returning `1` at all. It
sits above the small codes AmigaOS programs conventionally return
(`RETURN_WARN` 5, `RETURN_ERROR` 10, `RETURN_FAIL` 20) and next to
[`--sanitize`](#-sanitize)'s `99`. A guest is of course still free to
return `98` itself, so the status is a strong signal rather than a
proof — the stderr diagnostic is the other half of the contract.

The one case where a normal run's own exit code is overridden: under
[`--sanitize`](#-sanitize), a run that reported any violation exits
`99` instead of the guest's own code, so a harness that only checks
the exit status doesn't pass a run that corrupted memory.

## `-v`, `--verbose`

Logs every emulated library call to stderr as it happens — library
name, LVO (library vector offset), and which handler serviced it:

```
volamos: dos.library(-948) -> PutStr
```

The most detailed of the two logging flags; useful for understanding
exactly what a guest program is doing, or diagnosing an unimplemented-
call failure by seeing the last few calls that succeeded first.

## `-s`, `--snoop`

A lighter-weight, `SnoopDos`-style alternative: logs only *resource-
opening* calls (`OpenLibrary`/`OldOpenLibrary`, `Open`) — what was
requested, and whether it resolved to a real/unimplemented library or
succeeded/failed for a file:

```
snoop: library "dos.library" -> base 0x00000C00 (real)
```

Useful for quickly seeing which libraries and files a real, unfamiliar
binary actually touches, without the full per-call firehose `-v`
produces. If both `-v` and `-s` are given, `-v` wins — its own per-call
output already includes the same detail inline.

## `-V`, `--volume NAME:hostdir`

Maps an Amiga volume `NAME:` onto a real host directory. Repeatable —
give it multiple times to map several volumes at once. See
[Volumes and Assigns](Volumes-and-Assigns.md) for the full path-
resolution model.

```sh
volamos -V SRC:/home/me/project -V DEST:/tmp/out fixtures/hello
```

## `-a`, `--assign NAME:target[+target...]`

Assigns a logical Amiga name `NAME:` to one or more existing Amiga path
targets (each itself an already-mapped volume, or another assign),
joined with `+` for a multi-assign search order — the real AmigaDOS
`ASSIGN NAME: target1 ADD target2 ...` idiom. Repeatable. See
[Volumes and Assigns](Volumes-and-Assigns.md) for the exact search-
order and recursive-assign semantics, with worked examples.

```sh
volamos -V SYS:/home/me/amiga -a LIBS:SYS:libsA+SYS:libsB fixtures/hello
```

## `--read-only NAME`

Makes the volume or assign `NAME` (from `-V`, `-a`, a config file or the
standard defaults) read-only to the program. Repeatable, and `NAME` may
have its trailing colon. Anything that would create, delete, rename,
write, or change the protection, comment, date or owner of an object
there fails with `ERROR_DISK_WRITE_PROTECTED`, and `Info` reports the
volume as "Read Only". See
[Volumes and Assigns](Volumes-and-Assigns.md#read-only-volumes-read-only)
for exactly what is protected.

```sh
volamos -V WORK:/home/me/project --read-only WORK some-tool
```

A name that isn't a volume or assign is an error (exit `98`), and one
with a path in it (`WORK:sub`) a usage error (exit `2`). The `.volamos`
key is `READ_ONLY`.

## `--no-sidecars NAME`

Keeps no `.uaem` metadata sidecar files for the volume or assign `NAME`, or
for every volume and assign with `*`. By default `SetProtection`,
`SetComment` and `SetFileDate` write a `<name>.uaem` file beside the host
file, which a host directory (a project, a git tree) can do without. Repeatable.
See [Metadata sidecars](Volumes-and-Assigns.md#metadata-sidecars-no-sidecars)
for what changes.

```sh
volamos -a SRC:/home/me/project/src --no-sidecars SRC some-tool
volamos --no-sidecars '*' some-tool
```

`NAME` follows the same rules as for `--read-only`: a name that isn't a
volume or assign is an error (exit `98`), one with a path in it a usage error
(exit `2`). The `.volamos` key is `NO_SIDECARS`.

## `--path DIR`

Adds directories to the command search path. A bare command name given to
`System()`, `Execute()` or `Run` (so what a tool such as `smake` runs,
which names the binary without a directory) is looked for in the current
directory, then in these directories in the order given, then in `C:`, as a
Shell does with the list the `Path` command builds. Each directory is an
Amiga path (`SYS:Tools`, `WORK:bin`, a directory on a
[mounted disk image](Volumes-and-Assigns.md#disk-image-volumes)), and
`--path` can be repeated for several. A directory that can't be locked is a
warning (it is left out), not an error, and one that can't be read when a
command is looked for is skipped.

```sh
volamos -V SC:/home/me/sasc --path SC:c --path SC:bin smake
```

The list is the initial process's `cli_CommandDir`, so the real `Path`
command shows it, and a `Path ADD` or `Path RESET` done by the program itself
(through `RunCommand`, or under [`--shell`](#-shell)) changes what is searched
next. A command started with `System()` or `Execute()` begins with a copy of
its caller's list, but a `Path ADD` it does is its own: it doesn't reach the
caller. The `.volamos` key is `PATH`, and a name with a volume in it
(`SYS:tools/cc`) is never searched for.

## `-D`, `--disk IMAGE[,rw][,unit=N][,removable][,mount=NAME][,part=NAME][,mountall]`

Exposes a raw disk image to the guest as a `scsi.device` unit. `IMAGE`
is an ADF, HDF or hard-disk image file, or the same compressed with gzip
(`.adz`, `.hdz`: the file is recognised by its contents, not its name);
the guest opens it with
`OpenDevice("scsi.device", UNIT, ...)` and reads and writes it by sector,
with the trackdisk, TD64, NSD and `HD_SCSICMD` commands listed under
[`scsi.device`](Supported-Libraries.md#scsidevice). Repeatable.

```sh
volamos -D disk.hdf,rw some-disk-tool 0
```

- **Read-only by default.** Writes fail with `TDERR_WriteProt` (28), and
  `TD_PROTSTATUS` says so, unless the image is given with `,rw`.
- **The file is locked** for as long as volamos runs: shared for a
  read-only image, exclusive for a writable one, so two runs can't write
  one image at once. A file that is in use is an error (exit `98`).
- **Units** are numbered from 0 in the order the images are given, or
  `,unit=N` picks one (0 to 99). A unit with no image fails to open with
  `TDERR_BadUnitNum` (32), and a unit of 100 or more, which names another
  controller board, with `HFERR_NoBoard` (50).
- **`,removable`** makes the unit's media something the guest can eject
  and insert (`TD_EJECT`, or `START STOP UNIT` with LOEJ): the unit then
  reports `DGF_REMOVABLE`, a change interrupt left with `TD_ADDCHANGEINT`
  runs at each change, `TD_CHANGENUM` goes up by one for each, and a read
  with no disk fails with `TDERR_DiskChanged`. The image file stays open
  and locked throughout. Without it the unit's media is fixed and
  `TD_EJECT` fails with `TDERR_NotSpecified`.
- **A gzip-compressed image is read-only.** It is decompressed into memory
  when volamos starts (up to 2 GiB; one that says it is bigger is refused
  without being decompressed), so it can't be opened with `,rw`, and a
  damaged one is an error that names the file. The file stays open and
  locked for as long as the disk is held, like a raw image.
- **The geometry** a disk with a Rigid Disk Block reports is the one in the
  RDB, so a partitioning tool that reads it back finds what it wrote.
- **A partition table that can't be read** (a bad checksum in one of its
  blocks, say) is reported on stderr as `volamos: warning: ...` and the disk
  is attached anyway, with the geometry made up for an image with no table:
  repairing it is what the guest's partitioning tool is for.
- **`,mount=NAME`** also makes the disk's OFS or FFS filesystem a DOS volume,
  `NAME:`, so the guest can `Lock`, `Open`, `Examine` and `LoadSeg` its files
  without going through the device. A disk with a Rigid Disk Block mounts its
  first filesystem partition, or the one `,part=NAME` names (by its drive name,
  `DH0` and so on, in either case); one without, an ADF or a bare HDF, mounts
  whole. It is read-only unless the image is `,rw`, and a disk that can't be
  mounted (no filesystem, or one that is damaged) is an error, exit `98`, that
  names the file. `NAME` can't be one a volume or assign already has (`SYS`,
  `C`, a `-V` or `-a` name), and `,mount=` can't be combined with
  `,removable`: a mounted volume doesn't follow the unit's media changes.
  See [Disk-image volumes](Volumes-and-Assigns.md#disk-image-volumes).
- **`,mountall`** mounts every OFS/FFS partition of the disk's Rigid Disk Block,
  each under its own drive name (`DH0:`, `DH1:`, ...), as a real Amiga does with
  the partitions on its drive. A partition that is some other filesystem is left
  alone, and one that can't be mounted (damaged, or its name already taken by a
  volume or assign) is a `volamos: warning:` on stderr while the rest still
  mount; if none can be, or the disk has no partition table, it is an error
  (exit `98`). It can't be combined with `,mount=`, `,part=` or `,removable`.
- The `.volamos` key is `DISK`, with the same value; a relative path is
  taken from the config file's directory.

A command the guest starts with `Execute()` or `System()` sees the same
units, disks, media and mounted volumes as its parent, so `tdeject` run that way ejects the
disk the parent is using.

An image shorter than one 512-byte block is an error, and a size that
isn't a whole number of blocks loses its tail. Without `,mount=` the image
is a raw disk to the guest, not a filesystem.

## `--var NAME=VALUE`

Starts the program with the local shell variable `NAME` set to `VALUE`,
as if it had called `SetVar(NAME, VALUE, -1, LV_VAR)` itself before
doing anything else: `GetVar`, `FindVar` and the process's `pr_LocalVars`
(libnix's `getenv()`) see it. Repeatable. Useful for tools that read their
configuration from variables, which would otherwise need a wrapper
script just to call `SetVar`.

- The value is everything after the first `=`, so it can contain `=`
  and can be empty (`--var NAME=`). Nothing is unescaped beyond what
  your shell does.
- Names are case-insensitive, as in AmigaOS. If a name is given more
  than once, the last one wins.
- A program it starts with `System()`, `Execute()` or `CreateNewProc()`
  gets a copy of the variables, as on AmigaOS.
- Only local variables. For a global one (`GVF_GLOBAL_ONLY`), put a
  file named after the variable in the directory `ENV:` points at.

```sh
volamos --var GREETING="hello there" --var DEBUG= myprog
```

The `.volamos` key is `VAR` (see
[Configuration Files](Configuration.md)).

## `--term-escapes auto|on|off`

Amiga console programs move the cursor, erase and set colours with
control sequences introduced by the single byte `$9B` (or `ESC [`), and
some of those sequences exist only on the Amiga. A host terminal shows
a lone `$9B` as garbage. With this on, volamos rewrites the program's
output for the terminal:

- `$9B` becomes `ESC [`, for the sequences that mean the same on a host
  terminal: cursor movement and positioning, inserting and deleting
  characters and lines, scrolling, tabs, colours and text styles
  (`SGR`), and auto-wrap (`?7h`/`?7l`).
- Erase in display/line (`J`/`K`) always erases to the end, as it does on
  the Amiga, whatever parameter the program gave.
- Cursor off and on (`CSI 0 SP p` / `CSI SP p`) become the host's
  `ESC [?25l` / `ESC [?25h`.
- Raw input events (`CSI n {` to ask for a class, `CSI n }` to stop) are
  not written to the terminal. volamos remembers the classes asked for
  and reports one of them: a resized terminal (class 12), see
  [Keyboard and Terminal Input](Keyboard.md#a-resized-terminal).
- Amiga-only sequences are dropped: page and line length, offsets, the
  Amiga-only `>` background-colour parameter of `SGR`,
  and the `SO`/`SI` shift into the Latin-1 upper half (the shifted
  characters themselves are kept). So are `ESC` sequences the Amiga
  doesn't define, such as `ESC ( 0`, which would switch the host
  terminal to line drawing.
- Colour numbers pass through unchanged. On the Amiga they pick palette
  pens rather than fixed colours, so expect your terminal's colours.

A sequence split across two `Write` calls is handled, including one a
program started and a command it ran with `System()` finished, and
`Write` still returns the number of bytes the program wrote.

The same setting covers input. In raw mode, host key sequences become
the Amiga's: cursor up `ESC [ A` arrives as `$9B A`. The window size
request (`CSI SP q`) is answered from the terminal's size, a resize of
the terminal is reported to a program that asked for it, and the
cursor position request (`CSI 6 n`) is passed to the terminal with its
answer translated back. See
[Keyboard and Terminal Input](Keyboard.md) for the full key map.

- `auto` (the default) translates output only when stdout is a
  terminal, so output redirected to a file or a pipe stays byte-exact,
  and keys only when stdin is a terminal.
- `on` always translates, for example into `less -R`.
- `off` never does.

The `.volamos` key is `TERM_ESCAPES`.

## `--term-charset auto|on|off`

Amiga text is ISO-8859-1 (Latin-1), so on a UTF-8 terminal an `é`
(`$E9`) or a `£` (`$A3`) shows as garbage. With this on, volamos
converts the program's output from Latin-1 to UTF-8. Only the
characters `$A0`–`$FF` change; the control codes `$80`–`$9F`, and the
`SO`/`SI` shift, are left to `--term-escapes`, so the two can be switched
separately.

It also covers input. UTF-8 typed at the terminal is converted to
Latin-1, and a character Latin-1 lacks becomes `?`. The program's
arguments are converted the same way, so `volamos echoargs café` passes
`caf$E9`; an argument that isn't UTF-8 is passed unchanged.

- `auto` (the default) converts only when the locale is UTF-8 (the first
  of `LC_ALL`, `LC_CTYPE` and `LANG` that is set). Output is converted
  only when stdout is a terminal, so output redirected to a file or a
  pipe stays byte-exact. Typed input is converted only when stdin is a
  terminal. Arguments are converted whenever the locale is UTF-8. On a
  host that doesn't set these variables, such as Windows, pass `on`.
- `on` always converts, piped stdin included; `off` never does.

The `.volamos` key is `TERM_CHARSET`.

## `--key HOSTKEY=AMIGAKEY`

Makes a host terminal key type an Amiga key in raw mode, for example
`--key F12=HELP` for the Help key a PC keyboard lacks. The option is
repeatable, either side can have a `Shift+` prefix, and it needs
`--term-escapes`. [Keyboard and Terminal Input](Keyboard.md) lists the
key names and the default map.

The `.volamos` key is `KEY`, one line per mapping.

## `--cwd AMIGAPATH`

Sets the guest's initial current directory. Default: **the host's current
directory**, so a relative name given to a program means what it does in a
shell. If a volume covers it the guest starts there (`WORK:src/foo`, the deepest
volume that does); if none does, a volume `WORK:` is made for the directory
and the guest starts at its root. A `WORK:` of your own (a `-V` or `-a` of that
name) is left alone, and then the old default applies, as it does with
[`--no-defaults`](#-defaults-no-defaults): the first `-V` volume's root if any
`-V` was given, else the first `-a` assign's root, else `root:` (relying on
`--auto-assign` to resolve it — see below).

```sh
cd ~/project && volamos ~/amiga/sasc/c/sc LINK example.c   # example.c is found
volamos -V SRC:/home/me/project --cwd SRC:subdir fixtures/hello
```

This means a program started with no flags can see (and, unless you add
[`--read-only`](#-read-only-name), change) the files in the directory you are
in. A guest's `..` stops at the root of its volume, so a build that goes up out
of the directory it was started in needs a `-V` for a wider one.

## `--auto-assign HOSTDIR`

A fallback for any volume/assign name volamos doesn't otherwise know
about: `NAME:` resolves to `<HOSTDIR>/NAME` automatically, without
needing an explicit `-V`/`-a` for every name a guest program might
reference. See [Volumes and Assigns](Volumes-and-Assigns.md).

```sh
volamos --auto-assign /home/me/amiga-volumes fixtures/hello
```

## `--defaults`, `--no-defaults`

Whether the built-in standard-volume defaults (`SYS:`, `RAM:`, and the
standard `C:`/`S:`/`LIBS:`/`DEVS:`/`ENVARC:`/`T:`/`ENV:` assigns onto
them — see [Volumes and Assigns](Volumes-and-Assigns.md#standard-defaults))
apply at all. On by default; `--no-defaults` turns them off, restoring
the original "nothing configured means no filesystem at all" behavior:

```sh
volamos --no-defaults fixtures/hello
```

An explicit `-V`/`-a` for a name a default would otherwise supply
always wins — `-V SYS:~/amiga/wb31` shadows the default `SYS:`
entirely, and its own real `C:`/`Libs:`/etc. come along with it, same
as a real boot volume.

## `--volumes-dir HOSTDIR`

Overrides where the default `SYS:` volume's host directory lives
(default `~/.volamos.d/volumes`). Ignored if `--no-defaults` is given.

```sh
volamos --volumes-dir /var/lib/volamos/volumes fixtures/hello
```

## `--stack SIZE`

Overrides the guest stack region's size — default 64 KiB (65536
bytes). `SIZE` is a plain byte count, optionally suffixed `K`/`k`
(KiB) or `M`/`m` (MiB):

```sh
volamos --stack 256K fixtures/hello
volamos --stack 524288 fixtures/hello   # equivalent to --stack 512K
```

A value below the runtime's own minimum is silently clamped up to it,
mirroring real AmigaOS's own stack-size clamp behavior rather than
erroring. See [Getting Started](Getting-Started.md#4-see-a-runtime-safety-check-in-action)
for what happens when a guest program actually overflows its stack.

**A stack of the program's own is not an overflow.** Many programs
`AllocMem` a block and `exg d0,sp` to it, and a real Kickstart 3.1 or 3.2
objects to nothing of the kind (a call, `Forbid()` and a `Delay()` that
switches the task out, all on such a stack, in Copperline). So a stack
pointer found outside the task's stack but inside a live allocation of at
least 512 bytes is taken to be that, the block is its bounds until it is back
on the task's stack, and running off the end of the *block* is reported as an
overflow of the stack the program switched to (`--stack` doesn't help with
that one). The check only sees the stack pointer when a library is called,
so a runaway recursion that overshoots into another live block between two
calls is let through; the block directly below the task's stack, which a
descent reaches first, is not taken.

If `--stack` is close to or exceeds `--ram` (below), leaving no room
for the loaded program and the runtime's own guest heap, volamos fails
with a clear error rather than running at all:

```sh
$ volamos --ram 8K --stack 8K fixtures/hello
volamos: --stack 8192 is too large for --ram 8192: the loaded program ends
at 0x2224, and there must be room for the stack plus at least 4096 bytes
of guest heap after that -- increase --ram or decrease --stack
```

## Guest memory map

By default the guest's RAM follows the `--cpu`, like the machines that
CPU shipped in:

| `--cpu` | Chip (`$0`) | Zorro II fast (`$200000`) | Slow (`$C00000`) | CPU-board (`$08000000`) |
|---|---|---|---|---|
| `68000`, `68010` (24-bit bus) | 2 MiB | 8 MiB | 1.5 MiB | — |
| `68020` and later (32-bit bus) | 2 MiB | 8 MiB | — | 64 MiB |

The 24-bit machines get the most RAM a real 24-bit Amiga can address:
the rest of the 16 MiB space is I/O, devices and ROM, so it is not RAM
here either. `AllocMem` flags pick between the regions the way real
Kickstart does (see [Supported Libraries](Supported-Libraries.md)).

### `--chip SIZE`, `--fast SIZE`, `--slow SIZE`, `--accel SIZE`, `--z3 SIZE`

Resize one class of RAM. Classes you do not name keep the `--cpu`'s
default; a size of `0` removes a class. Same `SIZE` syntax as `--stack`
(a byte count, optionally suffixed `K`/`M`):

```sh
volamos --fast 4M fixtures/hello                 # a smaller Zorro II board
volamos --chip 512K --fast 0 --slow 512K prog    # an A500 with a trapdoor board
volamos --cpu 68030 --z3 128M --accel 0 prog     # Zorro III RAM, no CPU-board RAM
```

Each class lives at its standard address and has a limit: chip up to
2 MiB, `--fast` up to 8 MiB (the Zorro II window `$200000-$9FFFFF`),
`--slow` up to 1.5 MiB, `--accel` up to 128 MiB, `--z3` up to the
Zorro III window. Sizes are in 4 KiB units. A class the CPU's address
bus cannot reach is refused:

```
$ volamos --z3 32M fixtures/hello
volamos: invalid memory layout: z3 RAM ends at $11FFFFFF, beyond the 24-bit
address bus of the selected CPU -- ask for a 32-bit address bus with --cpu
68020 (or any later model)
```

Addresses outside every region — the device, CIA and custom-chip
windows, the Kickstart ROM range and (on a 32-bit CPU) anything above
the highest region — are unmapped: reads return 0 and writes are dropped, so a hardware probe
sees an empty bus (see [Differences from
vamos](Differences-from-vamos.md#hardware-probes-of-unmapped-address-space)).
A 68000/68010 has a 24-bit address bus, so there addresses above 16 MiB
wrap to 24 bits instead of being unmapped, and the top byte of an address
is ignored. That includes the memory volamos's native library calls
read and write on the program's behalf: a pointer with stray high bits (a
classic 68000 trick, or an uninitialised top byte) passed to `PutStr`
reads the string it points at, as it does on a real machine. Only the
*memory access* is masked; a call that compares the raw pointer value
(`FreeMem` on a tagged pointer, looking the block up) still sees the
tagged value. With a 32-bit `--cpu` the top byte is a real address bit.

The guest stack lives at the top of the one run of RAM that starts at
address 0 (chip plus an abutting `--fast`).

[`--sanitize`](#-sanitize) checks all of it: slow, Zorro and CPU-board RAM
are shadowed like chip and fast RAM, so an overrun, a use-after-free or
an uninitialised read in memory allocated there is reported the same way.
(The shadow map costs one byte per guest byte, but only the pages the
program's allocations and stack touch are ever committed, so a large
`--accel` or `--z3` is cheap unless the guest uses it.)

## `--ram SIZE`

The older, single-range spelling of the memory map: total RAM as chip
RAM for the first 2 MiB and one block of fast RAM above it, with no
slow, Zorro or CPU-board regions. Same `SIZE` syntax as `--stack`.
Without `--ram` the CPU's default memory map (above) is used. It cannot
be combined with `--chip`/`--fast`/`--slow`/`--accel`/`--z3`.

```sh
volamos --ram 4M fixtures/hello
volamos --ram 8M --stack 1M fixtures/hello   # room for a much larger stack
```

Raise it if a guest program needs more address space than the default
(e.g. a larger `--stack`, or a program that allocates a lot via
`AllocMem`).

**Above 16 MiB needs `--cpu 68020` or later.** A 68000 or 68010 has a
24-bit address bus, so 16 MiB is all it can address at all. Since the
guest stack sits at the top of the address space, a larger `--ram` would
put the stack pointer at an address the CPU cannot express — so volamos
refuses the combination rather than letting the program fail confusingly
later on:

```sh
$ volamos --ram 64M fixtures/hello
volamos: --ram 67108864 is more address space than a 68000 can reach: that
CPU has a 24-bit address bus, so it can only address 16777216 bytes, and the
guest stack at the top of a larger space would be at an address it cannot
express -- ask for a 32-bit address bus with --cpu 68020 (or any later
model), or lower the size to 16777216 or less (--ram on the command line,
RAM= in a config file)

$ volamos --ram 64M --cpu 68020 fixtures/hello
Hello from volamos
```

## `--cpu MODEL`

Picks the emulated CPU model. Default `68000` — the lowest common
denominator every Kickstart 3.1 machine shares. One of: `68000`,
`68010`, `68020`, `68ec020`, `68030`, `68ec030`, `68040`, `68ec040`,
`68lc040`, `68060`, `scc68070`.

```sh
volamos --cpu 68020 fixtures/hello
```

A binary compiled for a CPU floor higher than the emulated model (e.g.
`m68k-amigaos-gcc -m68020`, run under the default `--cpu 68000`) will
typically fail its own startup-time CPU check rather than running with
subtly wrong behavior — real toolchain startup code (`libnix` and
similar) checks `ExecBase.AttnFlags` and calls `Alert()` if the
running CPU doesn't meet what the binary was compiled for, and volamos
implements that check faithfully. If a real binary you're running
fails immediately with an `Alert` diagnostic, check what CPU floor it
was actually compiled for.

## `--fpu`, `--no-fpu`

Whether a coprocessor FPU is fitted. Only meaningful for
`--cpu 68020`/`68030`, where the default is no FPU (a plug-in
68881/68882 is genuinely optional on real hardware) — earlier models
have no coprocessor interface at all, so F-line (FPU) instructions
always trap on them regardless of this flag.

```sh
volamos --cpu 68020 --fpu fixtures/hello
```

The full `68040` and `68060` always have their on-die FPU on real
hardware — unlike `68020`/`68030`, there's no plug-in 68881/68882 to
leave out — so for those two the FPU **defaults present**: a plain
`--cpu 68040` or `--cpu 68060` means the full chip, FPU included, and
`--fpu` is a harmless no-op ([issues
#167](https://github.com/sidick/volamos/issues/167)/[#174](https://github.com/sidick/volamos/issues/174)).
With the FPU present, `AttnFlags` reports `AFF_68881|AFF_68882` as
well as `AFF_FPU40`, matching a real 68040/68060 system booted with
SetPatch (`68040.library`/`68060.library` loaded) — programs commonly
test `AFF_68881` alone to mean "an FPU is present"
([issue #175](https://github.com/sidick/volamos/issues/175)).
With [`--cpu-library`](#-cpu-library-file) the run starts before
SetPatch instead, with `AFF_FPU40` alone, and the library sets the pair.
`--no-fpu` combined with `--cpu 68040` is substituted to
`--cpu 68ec040` instead of silently having no effect, which is what it
did before this was fixed — `AttnFlags` told the guest there was no
FPU while FPU instructions still executed, a combination no real chip
has:

```console
$ volamos --cpu 68040 --no-fpu fixtures/hello
volamos: --cpu 68040 --no-fpu: the full 68040 always has its on-die FPU on real
hardware, so running as --cpu 68ec040 instead (which really has no FPU) -- pass
--cpu 68ec040 or --cpu 68lc040 directly to avoid this note
Hello from volamos
```

Pass `--cpu 68ec040`/`--cpu 68lc040` directly to skip the note.

An **explicit** `--cpu 68060 --no-fpu` is a different case: it selects
the genuinely FPU-less `68LC060`/`68EC060`, which the `m68k` crate
models directly (unlike the 68040, there's no separate `CpuType` to
substitute to). The crate's internal FPU-disabled exception delivery
bypasses this runtime's usual guest-exception interception entirely —
if the guest never installed its own FPU handler (the ordinary case
for `-m68020-60 -m68881`-compiled code, which assumes the FPU just
exists), it used to land on whatever garbage happened to be at the
real vector-11 slot, surfacing as a baffling "continuation stub
trapped ... with no pending continuation." The exception now goes
through exec's trap handling, to the task's trap code (see
[exec.library's traps](Supported-Libraries.md#execlibrary)), whose
default reports a clean stop that names the instruction:

```console
$ volamos --cpu 68060 --no-fpu a-68060-fpu-binary
volamos: a-68060-fpu-binary: unexpected CPU stop at 0x00002c02: f200 0000: FPU instruction on 68060 with no FPU (exception vector 11)
```

A guest that installs its own real FPU-probe handler before executing
any FPU instruction (the common "catch the exception, fall back to
software float" idiom) is unaffected — that write simply overwrites
exec's entry in the vector table like any other guest memory write.

A program can also ask the FPU to trap on a floating-point exception,
by setting its enable bit in the FPCR: divide by zero, operand error,
overflow, underflow, inexact result, signaling NaN, or branch on
unordered. Any FPU takes it, a 68881/68882 too. As on AmigaOS, the
exception goes to the task's trap code (`tc_TrapCode`). Where AmigaOS's
default puts up an alert, volamos's stops the run and names the
exception and the instruction that raised it:

```console
$ volamos --cpu 68030 --fpu a-program-that-enables-dz
volamos: a-program-that-enables-dz: unexpected CPU stop at 0x00003ee2: f22f 5420: floating-point divide by zero on 68030 (exception vector 50)
hint: the program enabled this exception in the FPCR ($0400) and has no trap handler for it
```

A program with its own trap code, or its own handler in the exception
vector, gets the exception. The trap code is called only for exceptions
in user mode. An exception in supervisor mode causes an alert on AmigaOS
and stops the run in volamos, whether the program installed a trap code or
not: for example, when the trap code executes an FPU instruction before
clearing the pending exception. An overflow
or underflow on a 68040 or 68060 without `--fpsp` stops whether enabled
or not; see [`--fpsp`](#-fpsp).

!!! note "Performance: software math libraries are faster than a real FPU"
    Programs that do floating-point math through `mathffp.library`/
    `mathtrans.library`/`mathieeedoubbas.library` (the common path for
    code that doesn't require a real 68881/882 — e.g. most `--cpu 68000`
    binaries) run at full host CPU speed under volamos, since those
    libraries are implemented as genuine host `f64`/`f32` arithmetic,
    not emulated 1980s FPU hardware. Programs that instead execute real
    F-line FPU instructions (needing `--cpu 68020`+ and `--fpu`) go
    through the `m68k` crate's *interpreted* FPU emulation instead,
    which is considerably slower — confirmed with a real BYTEmark 2.2
    Fourier run: `--cpu 68000` (library math) scored an index of 1.46
    (faster than a 233 MHz AMD K6 reference machine); the same binary's
    real-FPU path under `--cpu 68020 --fpu` scored 0.09, in line with
    the rest of the suite's plain-interpreted-CPU results. `--fpu`
    doesn't force a program to use one path or the other — that's
    determined by how the program itself was written/compiled — it
    just decides whether real F-line instructions execute instead of
    trapping.

<a id="-fpsp-emulate"></a>

## `--fpsp`

Software-emulates the instructions a real 68040 or 68060 removed from
silicon, instead of taking the real "unimplemented instruction"
exception a genuine chip does for them. The name comes from FPSP,
Motorola's Floating-Point Software Package, which `68040.library` and
`68060.library` install for the same job. The flag's original name,
`--fpsp-emulate`, still works, with a note on stderr suggesting the
new one.

- On `--cpu 68060`: most FPU transcendentals (`FSIN`/`FCOS`/`FATAN`/
  `FETOX`/`FLOGN`/`FMOD`/`FSCALE`/`FGETEXP`/`FGETMAN`/`FSINCOS`/...)
  plus a handful of integer ops (`MOVEP`, `CHK2`/`CMP2`, misaligned
  `CAS`/`CAS2`, 64-bit `MUL`/`DIV`).
- On `--cpu 68040`: a smaller, differently composed set — the same
  transcendentals plus `FINT`/`FINTRZ`/`FSCALE`, but none of the
  integer ops above (`FABS`/`FNEG`/`FSQRT` stay native, unlike on the
  68060).

Only meaningful with `--cpu 68040`/`68060`; a no-op for every other
`--cpu` model. Default: off — real hardware fidelity, matching every
other `--cpu` model's default behavior, so a 68040-FP-targeted binary
traps under either `--cpu 68040` or `--cpu 68060` unless this is given.
The trap stops the run and names the instruction, which is how a
compiler's test suite notices code that a real 68040/68060 can't run:

```console
$ volamos --cpu 68040 a-68881-binary
volamos: a-68881-binary: unexpected CPU stop at 0x000032ec: f200 0003: unimplemented FPU instruction on 68040 (exception vector 11)
hint: --fpsp adds trap handlers equivalent to 680x0.library
```

```sh
volamos --cpu 68060 --fpu --fpsp a-68040-fp-binary
volamos --cpu 68040 --fpsp a-68040-fp-binary
```

A floating-point overflow or underflow stops the run the same way. A
real 68040 or 68060 takes those two exceptions whether or not the program
enabled them, so that the FPSP can store the result a 68881 would have
(M68060 User's Manual 6.6.2, M68040 User's Manual 9.7.4.2 and 9.7.5.2).
The report names the instruction that overflowed:

```console
$ volamos --cpu 68060 a-68060-fp-binary
volamos: a-68060-fp-binary: unexpected CPU stop at 0x00003ee2: f22f 4820: floating-point overflow on 68060 (exception vector 53)
hint: --fpsp adds trap handlers equivalent to 680x0.library
```

With `--fpsp` the instruction completes with the 68881's result (an
infinity, here) and the exception is taken only if the program enabled
it.

A guest that installs its own handler at the Line-F vector (as
`68040.library`'s FPSP does) still gets the real exception, and so does
one that installs its own overflow or underflow handler.

On real hardware, that trap is exactly what lets AmigaOS's
`68040.library`/`68060.library` install FPSP/ISP software-emulation
handlers at boot (via `SetPatch`). volamos has no persistent,
cross-process boot state (every invocation is a single, fresh guest
process), so this flag gets you the same practical effect for a single
run without needing any real library file at all — or, to run the
*real* library's handlers instead of volamos's built-in ones, see
[`--cpu-library`](#-cpu-library-file).

### `--fpsp=data`

`--fpsp`, also spelled `--fpsp=full`, emulates everything the software
package does. `--fpsp=data` emulates only its work that depends on the
operands:

- a denormalized or unnormalized operand (vector 55);
- an overflow or underflow the program didn't enable (vectors 53 and 51).

The instructions the CPU lacks, `FMOVECR` and packed decimal still stop
the run. This is the mode for a compiler's test suite: a compiler can't
keep a program's values from needing the package, but must never emit an
instruction the CPU lacks for `-m68040` or `-m68060`. With `--fpsp=data`,
correct code runs, and code with such an instruction stops:

```console
$ volamos --cpu 68060 --fpsp=data a-68881-binary
volamos: a-68881-binary: unexpected CPU stop at 0x000041e6: f200 000e: unimplemented FPU instruction on 68060 (exception vector 11)
hint: the CPU lacks this instruction, which --fpsp=data leaves trapping; --fpsp emulates it
```

The value comes after `=`: `--fpsp data` would take `data` as the program
name.

### Built-in emulation or the real libraries?

For most programs the built-in emulation is the better choice, and it is
what `--fpsp` gives you: it needs no library files, it runs at
full speed, and its values are right. The emulation comes from the `m68k`
crate, whose transcendental functions follow Motorola's reference
68040/68060 software packages. The libraries real Amiga systems run
(`68040.library`, `68060.library`) are built from that same reference code
but are not identical to it, and a real 68882 differs from the reference in
places too, so the *exception flags* a program reads back can differ even
when the result value is the same.

The difference found so far, checked against real hardware (a 68882, a
68060 with `68060.library` 47.2 and a 68040 with `68040.library` 47.1):
`FATAN` of a denormalized operand (such as 2^-16383, the smallest extended
denormal). Motorola's reference package raises underflow as well as
inexact for it, and so does the built-in emulation; the real hardware and
both libraries set only inexact. The value is the same either way.
`FTWOTOX(-16384)`, a normal operand whose result underflows, agrees: underflow
and inexact on all of them.

Only that case has been compared. The reference code handles a denormal
operand the same way for every function whose result for a tiny operand is
the operand itself, so others may differ in the same way, but that is not
confirmed. A program only notices if it reads `FPSR` (or traps on underflow)
after such an operation; ordinary arithmetic is unaffected.

When you need what the real machine does, exactly, run the real library with
[`--cpu-library`](#-cpu-library-file) instead.

CLI-only: unlike most flags on this page, `--fpsp` can't be
set in `~/.volamos`/`.volamos` — silently swapping real hardware
behavior (a trap) for software emulation is exactly the kind of thing
a stale config file shouldn't be able to turn on for every future run
in a directory.

## `--cpu-library FILE`

Opens a real `68040.library` or `68060.library` before the program
runs, as `SetPatch` does at boot, so *its* FPSP/ISP handlers deal with
what the CPU left out of silicon, instead of volamos's built-in
emulation ([`--fpsp`](#-fpsp), which this cannot be
combined with). The library is real 68k code you supply (from your own
Amiga system, or an archive such as MMULib); nothing is bundled.

```sh
volamos --cpu 68060 --no-jit --cpu-library 68060.library -V LIBS:~/amiga/libs prog
volamos --cpu 68040 --no-jit --cpu-library 68040.library -V LIBS:~/amiga/libs prog
```

What it does, and needs:

- The file is opened by a prologue that runs before the program and
  jumps to its real start with every register as it was, so the library's
  init runs as it would on a booted machine: it patches `exec`, creates
  `fpsp.resource` and installs its handlers in the exception vector
  table.
- `AttnFlags` start as Kickstart sets them before `SetPatch`: a 68040 or
  68060 FPU is `AFF_FPU40` alone, and the library sets `AFF_68881` and
  `AFF_68882` once its handlers are in. AROS's `680x0.library` installs
  none when they are set already. Without `--cpu-library` the three are
  set from the start, as after `SetPatch`. A library that opens but
  leaves the two clear gets a `volamos:` warning after the run: programs
  that test `AFF_68881` saw no FPU.
- The libraries from MMULib need `mmu.library` too, found the ordinary
  way through `LIBS:` (`-V LIBS:DIR`, `-a LIBS:...`, or
  [`--libs-dir`](Supported-Libraries.md)). On `--cpu 68040` and
  `68060` they turn the MMU on, as they do on a real machine; on a model
  without one they take their no-MMU path.
- They also look for things a booted machine has: `input.device` on the
  device list, and `expansion.library` among the ROM modules
  (`mmu.library` asks where the ROM is), so stand-ins for both are added
  for the run. Neither does anything: `input.device` is a list entry
  whose functions are empty (the libraries patch one), opening it still
  fails as it always has, and there is still no ROM.
- With the MMU on, its page-table walks are memory reads, so
  [`--mem-wait`](#-mem-wait-spec) charges for them. A real CPU does them too,
  but the emulated one probably does more: it has a single 64-entry,
  direct-mapped translation cache for code and data together, where a 68040
  or 68060 has two of 64 entries, each 4-way set-associative. Benchmarks
  that need no FPSP took 2-3% longer than with `--fpsp`
  ([issue #705](https://github.com/sidick/volamos/issues/705)).
- The library's setup runs on the emulated CPU before the program, so it is
  part of the totals that `--clock-mhz` prints at exit: about 0.7 s at 25 MHz
  for MMULib's `68040.library` 47.1 with `--mem-wait a3640`. A program that
  times itself does not see it.
- A library that cannot be opened (its init refuses, or `mmu.library` is
  missing) ends the run with a `volamos:` error and exit `98` before the
  program starts, rather than leaving it to hit an unexplained FPU trap.
- A program started with `System()`/`Execute()` gets the library opened
  again in its own run, as every invocation starts from a fresh machine.
- With [`--sanitize`](#-sanitize), what the library's own code does is not
  reported: it is vendor code standing in for the CPU's microcode (the 68040
  FPSP, for one, works in the stack below `SP` while it rearranges an
  exception frame). Violations from the program under test, and from any other
  library, are reported as usual.

Use it with the matching `--cpu 68040`/`--cpu 68060`. `--no-jit` is
advisable: every transcendental becomes real guest code reached through
a hardware exception, as on a real machine, so it is also slower than
the built-in emulation. The point is exactness, which most programs do not need: the
built-in emulation is the better default, and [where the two
differ](#built-in-emulation-or-the-real-libraries) is small: for example
the smallest extended denormal through `FATAN` sets only the inexact flag under
the real `68040.library` 47.1 and `68060.library` 47.2 (as on a real 68882),
where the built-in emulation also raises underflow.

CLI-only, like `--fpsp`: running unvalidated 68k code is not
something a stale `~/.volamos` should switch on.

## `--timeout SECONDS`, `--max-instructions N`

Stop a run that goes on too long, for test harnesses and CI jobs that
would otherwise wrap every invocation in their own timeout:

- `--timeout SECONDS` stops it after that much host (wall-clock) time;
  fractions are allowed (`0.5`).
- `--max-instructions N` stops it after `N` guest instructions. `K`,
  `M` and `G` count in thousands, millions and billions (`500M`). The
  count covers the program and everything it runs with `System()` or
  `Execute()`, and doesn't depend on the host's speed or load: the
  same program with the same input stops at the same instruction every
  time, with or without `--jit` or `--clock-mhz`.

Either one stops a program that never calls a library at all, such as
one stuck in a loop. volamos then prints how many instructions ran and
where the program was, with a source location when the executable has
debug information, and exits **`97`**:

```console
$ volamos --max-instructions 2M fixtures/looper
volamos: fixtures/looper: instruction limit reached (2000000 instructions), at 0x00003404
$ echo $?
97
```

A program that sleeps in library calls between a few instructions (a
`Delay()` loop, with each sleep shorter than the second below) is
stopped by `--timeout` as the call it is in returns, with the same
report. So is a program that is running slowly -- under
`--sanitize`, or on a loaded machine: `--timeout` decides by whether
the program is executing instructions, not by how fast, and a program
that is gets the report above with its location, however long its
next check takes to come round.

A program blocked inside a library call that waits on the host, such
as reading the console or waiting on a socket, isn't running
instructions. `--timeout` ends it once that one call has been waiting
for a second past the deadline, without a guest location
(`timed out after 5s, while blocked in a library call waiting on the
host`). The terminal is restored and the temporary `RAM:` is removed
either way. The config keys are `TIMEOUT` and `MAX_INSTRUCTIONS`.

## `--date WHEN`, `--date-advance`, `SOURCE_DATE_EPOCH`

Compilers, assemblers and archivers embed the time, so the same build run
twice is not byte-identical. `--date WHEN` sets the guest's wall clock and
keeps it there:

```sh
volamos --date 2026-01-31T12:30:45 smake
SOURCE_DATE_EPOCH=1769862645 volamos smake      # the same, as reproducible-build tools set it
```

- `WHEN` is Unix seconds, or an ISO date and time (`2026-01-31`,
  `2026-01-31T12:30`, `2026-01-31T12:30:45`; a space may stand for the `T`,
  a trailing `Z` is allowed). From 1978 to early 2114, which is what an
  Amiga clock can hold.
- **When `--date` is not given, `SOURCE_DATE_EPOCH` does the same** (Unix
  seconds; an empty variable is ignored, and a value before 1978, such as
  the `0` some tools export, is taken as 1978-01-01). `--date` wins over it.
- **The clock stands still.** Every read of it gives `WHEN`:
  `DateStamp`, `GetSysTime`/`TR_GETSYSTIME`, `battclock.resource`,
  Intuition's `CurrentTime`, and the "Today" and "Tomorrow" that
  `DateToStr` substitutes. `Delay` and the timers still wait their time (under
  [`--clock-mhz`](#-clock-mhz-n), emulated time); a
  program that waits for the date to change, or times out by polling
  `DateStamp` or `GetSysTime`, sees none pass and waits forever.
- **`--date-advance` lets it run on** from `WHEN` with the host's elapsed
  time, for a program that compares dates across a `Delay`. The run is then
  no longer byte-reproducible. It is an error without `--date` or
  `SOURCE_DATE_EPOCH`.
- **The guest reads UTC.** A pinned clock ignores the host's time zone
  (`loc_GMTOffset` is 0 and file dates are shown in UTC), so a date typed
  here is the date the guest shows and two machines in different zones
  agree. Without `--date` the clock is the host's, in the host's zone, as
  before.
- **`ReadEClock` is not part of it.** It counts intervals rather than
  telling the date; `--clock-mhz` makes it deterministic.
- File dates of a host-backed volume (`Examine`'s `fib_Date`) are still the
  files' own times on the host.

The config keys are `DATE` and `DATE_ADVANCE`.

## `--jit`, `--no-jit`

Whether guest code runs through the `m68k` crate's trace JIT
(`CpuCore::run_batch`) instead of stepping one instruction at a time.
Default: off — the plain interpreter is this runtime's correctness
reference, and every emulated library call still traps out to volamos
identically either way, so `--jit` never changes a program's observable
behavior, only its speed.

```sh
volamos --jit fixtures/hello
```

!!! note "Where the win actually shows up"
    volamos is a Wine-style HLE runtime: guest code traps out to Rust on
    essentially every AmigaOS library call, and the JIT only accelerates
    the CPU-bound work *between* those traps (compiling hot
    backward-branch loops). For trap-dense glue code that spends most of
    its time inside library calls, `--jit` has little to offer. For
    CPU-bound guest work — the case that actually motivated this flag —
    compiling a real 577-line C source (`sc guiprof.c`, SAS/C 6.58)
    dropped from ~3.1s to ~2.3s of CPU time (a ~25% reduction) with
    `--jit`, though wall-clock barely moved, since most of `sc`'s wall
    time isn't CPU-bound at all. Expect `--jit`'s benefit to scale with
    how CPU-heavy the guest program's own work is, not with how many
    library calls it makes. A purely CPU-bound benchmark shows the full
    effect: [CoreMark 1.0](https://github.com/eembc/coremark) (`-O2
    -m68020 -msoft-float`, `--cpu 68020`) scores 198.2 iterations/sec
    interpreted and 537.1 with `--jit` (volamos 0.3) — for comparison,
    `vamos` scores 270.6 on the same binary with no JIT of its own.

    | Runtime | CoreMark 1.0 |
    | --- | --- |
    | `vamos` | 270.6 |
    | volamos 0.2, interpreter | 105.9 |
    | volamos 0.2, `--jit` | 445.1 |
    | volamos 0.3, interpreter | 198.2 (~1.9x faster than 0.2) |
    | volamos 0.3, `--jit` | 537.1 (~1.2x faster than 0.2) |

## `--clock-mhz N`

Makes `timer.device`'s `ReadEClock` report **emulated** time — derived
from the CPU's own emulated cycle count at `N` MHz — instead of host
wall-clock time. `N` may be fractional (e.g. `--clock-mhz 25` or
`--clock-mhz 7.14`). Default: off (host clock, as always). This exists
for reproducible, host-load-independent compiler A/B benchmarks: two
`ReadEClock` calls bracketing some guest work measure how many m68k
cycles actually ran, not however long the host machine happened to take
around them (which varies with scheduling noise, thermal throttling,
whatever else is running on the box at the time).

```sh
volamos --clock-mhz 25 fixtures/hello
```

Cannot be combined with an explicit `--jit`: the trace JIT
(`CpuCore::run_batch`) never tracks a cycle count at all, so there would
be nothing for `--clock-mhz` to derive `ReadEClock`'s reported time
from. `--clock-mhz` implies the plain interpreter path either way
(equivalent to `--no-jit`, the default) — only an *explicit* `--jit` on
top of it is refused.

Also cannot be combined with [`--sanitize`](#-sanitize): the
cycle-counted execution path `--clock-mhz` uses
(`M68kCpu::run_via_cycles`) doesn't run the sanitizer's per-instruction
shadow-map hooks at all, so `--sanitize` would silently check nothing
while still printing a normal-looking summary — refused for the same
"an explicit error beats a silently wrong answer" reason as the `--jit`
conflict above.

**Waiting is in emulated time too.** `Delay`, `timer.device`'s
`TR_ADDREQUEST` requests, the scheduler's time slice and the interval at
which a task with a `tc_Launch` is interrupted are all measured against that
same clock, so what a program sees of time is consistent and does not depend
on how fast the host is: a `Delay(50)` between two `ReadEClock` calls reads
one second apart, which the guest used to see only as the cycles it ran, and
which task runs when no longer varies with host load. A wait costs the host
nothing: when every task is blocked and the next event is a deadline, the
clock simply advances to it (those cycles count in the exit report like any
others). With the same options and inputs, a run's timing, and so what its
tasks print and write, is the same every time.

What stays on the host's clock is real I/O and the date: `bsdsocket.library`
waits and timeouts, the terminal's timeouts, and `GetSysTime`,
`TR_GETSYSTIME`, `DateStamp` and `CurrentTime`, which still read the real
host clock (see [`--date`](#-date-when-date-advance-source_date_epoch)) — a
benchmark run under `--clock-mhz` doesn't think it's 1978. A program that
sleeps on a socket under `--clock-mhz` still waits for the real network, and
`--date-advance` follows the host's elapsed time, so it hardly moves while the
guest's waits cost none.

When `--clock-mhz` is active, volamos also prints the run's total at
exit, on stderr:

```console
$ volamos --clock-mhz 25 ./bench
...program output...
volamos: 422158 emulated cycles, 0.016886 s at 25 MHz
volamos: 36581 instructions, 83754 bus accesses (66532 read / 17222 write), 11.54 cycles/instr, 2.29 accesses/instr
volamos: 183 native library calls ran in zero emulated cycles: exec.library/CopyMem x120, dos.library/Write x41, dos.library/Read x12, exec.library/AllocMem x6, dos.library/Open x2, and 2 more; CopyMem/CopyMemQuick moved 491520 bytes natively
```

The second line exists to make a run's **memory intensity** visible from
the run itself. volamos bills no bus wait states (see the warning below),
so its emulated time is close to real hardware for arithmetic-bound code
and very optimistic for bus-bound code — measured between 1.02x and 25x
against cycle-paced hardware, monotonic in memory intensity
([issue #105](https://github.com/sidick/volamos/issues/105)). Cycles and
seconds alone don't say which end of that range a workload sits at;
accesses per instruction does, with no second runtime to compare against.

The third line exists because native library handlers run in **zero
emulated cycles** (see the warning below): it reports how many library
calls were serviced natively — the top handlers by call count, and the
total bytes `CopyMem`/`CopyMemQuick` were asked to move, since a guest
`memcpy` routed through exec's `CopyMem` is the classic way a
benchmark's real work silently bypasses the cycle count. A run whose
copying "took no time" now says so in its own output
([issue #109](https://github.com/sidick/volamos/issues/109), prompted by
a real GCC-patch benchmark where a memcpy test "improved" 49% under
volamos against 5% on real hardware). The line is omitted entirely when
the guest made no library calls at all.

Two things to know before reading the ratios:

- **`read` includes instruction fetch.** The bus methods can't tell a
  fetch from a data read, so accesses/instr has a floor a little above
  1.0, and it's the margin *above* that floor that indicates data
  traffic. On two deliberately-opposite `-O2` loops: a byte-copy loop
  measures 2.67 accesses/instr, a register-only arithmetic loop 1.27.
- **`write` is the clean signal**, carrying no fetch component — 819308
  writes for that copy loop against 110 for the arithmetic one. That's why
  the two are reported separately rather than only as a total.

The line goes to stderr so a harness parsing the guest program's own
stdout never sees it, and it is printed even when the run ends in an
error — a benchmark that died part-way still burned the cycles it
burned. Without `--clock-mhz` nothing is printed, because on the default
execution path no cycle count exists to print (see the warning below).

This makes an *uninstrumented* binary measurable: the guest does not
have to call `ReadEClock` and report its own elapsed time. (`vamos -v`
has reported an equivalent `total cycles:` line for its own runs all
along; the two agree closely — the same `ehtest` binary measures 340,020
cycles under volamos against vamos's 339,044 at 68000, and 157,436
against 155,855 at `--cpu 68020`, despite entirely independent cycle
models.)

!!! warning "Read this before trusting the numbers"
    - **This is the slowest execution mode volamos has.** Measured with
      [CoreMark 1.0](https://github.com/eembc/coremark)
      (`~/src/external/coremark/coremark.amiga`, `-O2 -m68020
      -msoft-float`, `--cpu 68020`, host wall-clock throughput —
      completed iterations divided by real elapsed seconds, three runs
      averaged per mode, since `--clock-mhz` redefines the `ReadEClock`
      CoreMark itself times against, so its *self-reported*
      iterations/sec isn't a valid host-speed comparison once
      `--clock-mhz` is active): the default interpreter (`--no-jit`)
      manages ~217 iterations/sec, `--clock-mhz 25` (`CpuCore::
      run_for_cycles`, the `m68k` crate's transaction-exact,
      cycle-accurate path) manages ~97 — about **2.2x slower** than
      `--no-jit`, and about **7x slower** than `--jit`'s ~680. It's
      opt-in, for benchmarking, not for everyday use.
    - **volamos's memory bus has no wait states.** `FlatMemory` is a
      flat `Vec<u8>` with no `sync`/bus-timing model at all — unlike
      real Chip/Fast RAM, which real hardware (and
      [Copperline](https://github.com/sidick/copperline), volamos's own
      hardware-timing oracle) bills real contention cycles for.
      Memory-bound guest code will still report a different emulated
      time than real hardware for this reason, even with a
      correctly-configured `--clock-mhz`.
    - **Time spent inside volamos's own native-Rust library handlers is
      free.** Every `dos.library`/`exec.library`/... call this runtime
      implements natively (see [Supported Libraries](
      Supported-Libraries.md)) costs *zero* emulated cycles — it's host
      code, not guest instructions. A workload dominated by, say,
      `CopyMem` will report an emulated time implying it spent no time
      there at all, because from the CPU's point of view, it didn't.
      The native-calls line above is this caveat's counterweight: the
      zero-cycle work is itemized, so it's visible even though it's
      unbilled.
    - **So is time spent inside a guest callback volamos single-steps
      rather than runs**, for the same reason: `RawDoFmt`'s
      `PutChProc` callback and `Supervisor`'s routine are both executed
      one instruction at a time through a separate, non-cycle-counting
      path, so guest code reached that way is just as invisible to
      `--clock-mhz` as a native library handler is.
    - **A `System()`/`Execute()`-nested program gets its own, separate
      cycle counter, starting back at zero.** A parent process's
      `ReadEClock` calls bracketing a `System()` call will see that
      child's entire run as contributing (close to) zero elapsed time,
      since the child's cycles accumulate into its own nested runtime
      instance, never the parent's. This is deliberate (nesting a
      shared counter through a separately-constructed `Runtime` would
      be significant extra plumbing for a benchmarking edge case), but
      it means a benchmark that shells out mid-measurement will
      under-report.

**Misaligned data accesses take extra clocks** from the 68020 up, so a
compiler that uses them to save instructions doesn't look better than it
is:

| CPU | Accesses that cross a multiple of | Extra clocks |
| --- | --- | --- |
| 68020 | 4 bytes | 3 |
| 68030 | 4 bytes | 2 |
| 68040 | 8 bytes for reads, 16 bytes for writes | 1 |
| 68060 | 4 bytes | 1 for reads, 2 for writes |

The figures for the 68020, 68030 and 68040 are Motorola's, for memory
without wait states, or for data in the cache on the 68040. Those for the
68060 were measured with data in the cache, on an A3000 with a TF4060
accelerator (68060 at 50 MHz) on 2026-12-11. `--mem-wait` adds its own
clocks to them. The 68000 and 68010 aren't affected: there, word and longword
accesses to odd addresses cause an address error.

**`--cpu 68060` times as a booted machine, not a freshly reset one.**
A reset 68060 issues one instruction at a time; it is `68060.library`,
at boot, that switches on superscalar dispatch (`PCR.ESS`). volamos has
no boot sequence to run that, so it sets `PCR.ESS` itself at startup,
the same post-`SetPatch` stance as the `AFF_68881`/`AFF_68882` flags
above. The effect is on reported cycle counts only, never on results:
independent integer instructions pair, so pairable code costs well under
a cycle per instruction instead of one or more. Counts reported by
earlier volamos versions for `--cpu 68060` were scalar and run higher on
such code (about 4x on a synthetic loop of independent `addq`s — the
ratio depends heavily on the code), so don't compare them against new
ones.
Superscalar dispatch is also what lets [`--cache`](#-cache) matter on
the 68060 at all, since pairing needs both instructions to stream from
the instruction cache.

The same library also turns on the **branch cache** (`CACR.EBC`) and the
store buffer (`CACR.ESB`); this was read off the real `68060.library`'s own
init code rather than assumed. volamos starts `--cpu 68060` with both set
too. `EBC` is the one that changes timing: a correctly predicted taken
branch folds out of the instruction stream, so branchy code reports fewer
cycles — 3% to 14% fewer on four small compiled loops (integer ALU, memory,
calls, and a branchy kernel) at 25 MHz, so treat that as indicative rather
than typical. Results are unchanged, and so is every other CPU model. A
`Supervisor()` routine can still switch the branch cache off with `movec` to
`CACR` (the instruction is privileged), which is honoured. The library's
`CacheControl()` patch only ever changes the instruction and data cache
enables, so a `CacheControl()` call cannot turn it off; volamos mirrors those
two enables into `CACR`, so reading it back with `movec` agrees with what
`CacheControl()` reports. As with the superscalar change, 68060 cycle counts
from earlier volamos versions are higher on such code and are not
comparable.

## `--cache`

Models a direct-mapped instruction cache, sized by `--cpu` (256 bytes on
68020/68030, 4096 bytes on 68040/68060 — 68000/68010 have no on-chip
cache on real hardware, so this is a no-op there), so a loop larger than
the cache — or extra code size from `-Os` vs `-O2`, block duplication,
etc. — shows up in [`--clock-mhz`](#-clock-mhz-n) timings instead of
every instruction fetch being treated as a free cache hit
([issue #148](https://github.com/sidick/volamos/issues/148)).

```sh
volamos --clock-mhz 25 --cache fixtures/hello
```

Meaningless without `--clock-mhz`: that's the only execution path that
reports a cycle count for a modeled cache hit/miss to affect. Off by
default so existing `--clock-mhz` numbers stay comparable across runs
(opt in, as issue #148 asked).

`CacheClearU`/`CacheClearE` flush the model, matching real AmigaOS's own
cache-coherency convention for self-modifying code and freshly loaded
code.

**On `--cpu 68040`, `--cache` only changes timing together with
[`--mem-wait`](#-mem-wait-spec).** The `m68k` crate's 68040 timing
model assumes every instruction fetch hits the cache, so a miss costs
nothing unless the host charges it
([benletchford/m68k-rs#248](https://github.com/benletchford/m68k-rs/pull/248)
added the hook for that). With both flags, volamos models the real
68040 instruction cache — 4 KiB, four-way set-associative, 16-byte
lines — and bills each line fill at `--mem-wait`'s read-line figure
(32.6 clocks with `a3640` at 25 MHz). A loop that fits the cache pays its cold
fills once; one that doesn't pays on every pass. Without `--mem-wait`
there is no fill cost to charge, so `--cache` on a 68040 changes
nothing besides `CacheClearU`/`CacheClearE` bookkeeping.

Known gap:

- **Instruction fetches only.** Data-cache and memory-latency modeling
  live behind [`--mem-wait`](#-mem-wait-spec) instead.
  `CacheControl`'s `CACRF_EnableI` toggle isn't wired to the model
  either — `--cache` is an unconditional CLI-level choice for the whole
  run, not something a guest can turn on/off at runtime.

## `--mem-wait SPEC`

Models a data cache and memory latency, so code whose working set
doesn't fit — or data in slower memory — costs what it costs on real
hardware instead of being free
([issue #148](https://github.com/sidick/volamos/issues/148)). Requires
[`--clock-mhz`](#-clock-mhz-n), the only execution path that keeps a
cycle count to charge against; without it volamos exits with an error
rather than silently modeling nothing.

`SPEC` is either a preset or your own numbers:

| `SPEC` | Read line fill | Write | At 25 MHz (clocks) | What it measures |
| --- | ---: | ---: | ---: | --- |
| `a3640` | 1304 ns | 368 ns | 32.6 / 9.2 | A4000 motherboard RAM through a 25 MHz A3640 |
| `zorro3` | 2132 ns | 524 ns | 53.3 / 13.1 | Zorro III RAM on the same machine |
| `chip` | 3416 ns | 856 ns | 85.4 / 21.4 | Chip RAM through the same card |
| `b1260` | 15.8 clocks | 12.75 clocks | same | RAM on a 50 MHz 68060 Blizzard 1260 in an A1200 |
| `bfg9060` | 13.15 clocks | 9.1 clocks | same | RAM on a 50 MHz 68060 BFG9060 in an A4000 |
| `READ` | `READ` | `READ` | | Both costs the same, in clocks (or ns with a suffix) |
| `READ,WRITE` | `READ` | `WRITE` | | e.g. `32.6,9.2` clocks, or `1304ns,368ns` |

Three more presets are for the `chip=` class
([below](#costing-a-class-of-ram)) and cost **one access**, not a line:

| `SPEC` | Read | Write | What it measures |
| --- | ---: | ---: | --- |
| `a4000-030-chip` | 1134 ns | 568 ns | Chip RAM, one longword access, from a 25 MHz 68030 board in an A4000 (measured) |
| `b1260-chip` | 855 ns | 680 ns | Chip RAM, one longword access, from a 50 MHz 68060 Blizzard 1260 in an A1200 (measured) |
| `a3640-chip-est` | 1422 ns | 856 ns | Chip RAM through a 68040/68060 card's bridge: the write is measured, **the read is an estimate** |

[Memory timing figures](Memory-Timing.md) says where every figure comes from,
how the estimate is made, and how to measure your own machine and send it in.

A preset given in nanoseconds is a time, and volamos turns it into CPU
clocks at [`--clock-mhz`](#-clock-mhz-n): motherboard, Zorro III and chip
RAM are bus-bound, so a line costs the same time whatever the CPU's clock
is, and the same preset is twice the clocks at 50 MHz as at 25 MHz. RAM on
the CPU card itself runs in step with the CPU, so `b1260` and `bfg9060` are
in clocks and cost the same number of them at any `--clock-mhz`. Your own
figures work the same way: a bare number is clocks, used as given, and one
with an `ns` suffix is a time, converted at `--clock-mhz`. Every preset
describes the real machine it was measured on, and the numeric form is there
for any other.

For a 68060, prefer `b1260`: its write figure is what writing a cached line
back costs, which is what volamos charges for, where the `bfg9060` one is the
cost of a single store. Both describe the card's own RAM only, so give chip
RAM its own cost beside them ([below](#costing-a-class-of-ram)), as the second
example does.

```sh
volamos --cpu 68040 --clock-mhz 25 --mem-wait a3640 ./bench
volamos --cpu 68060 --clock-mhz 50 --mem-wait b1260,chip=b1260-chip ./bench
```

### Costing a class of RAM

By default one cost applies to all of guest memory, chip RAM included, and
every access goes through the modeled data cache. Real memory isn't like
that: chip and slow RAM are **cache-inhibited** (the custom chips write
them by DMA, so `68040.library` maps them that way), and Zorro III, the
motherboard and a CPU card's RAM each run at their own speed. Give a class
a cost of its own after the cost of all memory, comma-separated:

```sh
volamos --cpu 68040 --clock-mhz 25 --mem-wait a3640,z3=zorro3,chip=1130ns ./bench
```

| Part | Spelling | Meaning |
| --- | --- | --- |
| `CLASS` | `chip`, `slow`, `fast`, `accel`, `z3` | the same names as `--chip`, `--slow`, `--fast`, `--accel` and `--z3` |
| `COST` | `READ` or `READ/WRITE` | clocks; with an `ns` suffix, nanoseconds converted at `--clock-mhz`; one figure covers both |
| `COST` for `fast`, `accel`, `z3` | a preset name too | the preset's line fill and write |

- **`fast`, `accel` and `z3` keep the cache model**, with their own line
  fill and write costs: a line from Zorro III RAM costs what the `z3`
  figure says, and a dirty line is written back at the cost of the RAM it
  came from.
- **`chip` and `slow` bypass the cache.** Their figure is *per access*, for
  reads and writes alike, so four longwords from one chip line cost four
  accesses and a store is never free, whatever the part's write policy.
  The line-fill presets are refused for them, because filling a 16-byte
  line is not what one access costs; use `a4000-030-chip` (measured on a
  68030 board), `b1260-chip` (measured on a 68060 card), `a3640-chip-est` (the read is an estimate for a 68040 or
  68060 card, see [Memory timing figures](Memory-Timing.md)), or a figure
  of your own: `memprobe` in `tools/` measures it on a real machine.
- **Without `CLASS=COST` nothing changes**: chip RAM is cached like the
  rest, and every number recorded before this existed is the same.
- The cost of all memory can be left out (`--mem-wait chip=1130ns`), in
  which case everything not given a class is free and the cache is still
  modeled.
- **Instruction-fetch fills** (`--cache` on a 68040) are still billed at the
  cost of all memory, whatever class the code is in: with
  `--mem-wait chip=1130ns` alone they are free.
- The exit report counts the cache-inhibited accesses separately, because
  they touch no line: "N reads and M writes were cache-inhibited bus
  accesses (chip or slow RAM)".

The exit report gains a line showing how the cache behaved, which is
what explains the cycle count — the same loop over a working set that
fits and one that doesn't produce the same instruction stream and very
different timings:

```
volamos: 1153860 emulated cycles, 0.046154 s at 25 MHz
volamos: modeled memory: 67275 data reads touching 67378 cache lines — 50835 hits, 16543 line fills (75.4% hit) — and 1523 writes causing 33 dirty-line writebacks
```

### The model

- **Each part's real organization**, because all three columns here
  change the answer:

  | `--cpu` | data cache | ways | stores |
  | --- | --- | --- | --- |
  | 68000 / 68010 / 68020 | none | — | straight to the bus |
  | 68030 | 256 B | 1 (direct-mapped) | write-through |
  | 68040 | 4 KiB | 4 (64 sets) | copyback |
  | 68060 | 8 KiB | 4 (128 sets) | copyback |

  16-byte lines throughout, with pseudo-random replacement on the 68040,
  which is the same in every run. The 68060's replacement is not
  documented, and is modeled the same way. "No data cache" is a real
  answer rather than "unmodeled" — the 68020 has an instruction cache
  and no data cache — so `--mem-wait` applies on every `--cpu`.
- **Reads are charged per line fill, not per access.** The preset
  numbers were measured with a 16-byte stride, i.e. one full line fill
  per read, so charging them per *access* would overcharge ordinary
  sequential code about fourfold. Four consecutive longword reads share
  one line and cost one fill.
- **Stores follow the part.** Write-through (68030) bills every store.
  Copyback (68040/68060 — what `68040.library` configures for fast RAM,
  so what programs actually run under on the Amiga) bills nothing for a
  store that hits, allocates the line on one that misses by reading it
  in first as the hardware does, and pays once — as a single 16-byte
  burst — when a dirty line is evicted. So repeated stores into live
  data (stack spills, accumulators) are free, while streaming stores
  into cold memory still pay their fill and eventual writeback.
- **Why associativity is modeled rather than simplified away.** A
  direct-mapped model invents conflict misses a real 4-way part never
  has, and the noise is bigger than the signal: two GCC builds of
  Dhrystone with *identical* read and write counts differed 50% in line
  fills — 4.5% of runtime — purely from two hot addresses aliasing, on
  a working set that fits 4 KiB several times over.
- **Flushed by `CacheClearU`** (the unified clear, which flushes both
  caches) **and by `CacheClearE` with `CACRF_ClearD`** — and under
  copyback a flush charges every dirty line's writeback, which is why
  `CacheClearU` is the expensive one on a 68040. The two bits are
  honored separately, so a guest clearing only its data cache after a
  DMA transfer keeps `--cache`'s instruction-cache residency, and a
  guest clearing only `CACRF_ClearI` after building code keeps its data
  lines.
- **Fractional clocks accumulate** rather than truncating per access, so
  a long run does not drift low by up to 2%.
- **The charge is additive**, on top of the cycles the CPU timing model
  already bills for the access. That model assumes zero wait states but
  isn't free — a cache-hit load costs a clock or two — while the
  measured figure is the whole cost of the access on real silicon. So a
  line fill is billed roughly 1–2 clocks high out of 32.6 (about 5%),
  biasing `--mem-wait` numbers slightly against memory. Subtracting a
  nominal hit cost would need a per-CPU figure the `m68k` crate doesn't
  expose, and a fixed-direction bias largely cancels in the A/B
  comparisons this is for.

Two things it deliberately doesn't do:

- **Instruction-fetch misses are charged on `--cpu 68040` only, and
  only with `--cache`.** The 68020/68030/68060 timing models take cache
  residency themselves rather than a fill cost (see
  [`--cache`](#-cache)).
- **The presets are not per class.** `a3640`, `zorro3` and `chip` are one
  cost for all memory, as above; costing chip RAM as chip RAM needs
  [`CLASS=COST`](#costing-a-class-of-ram) and a figure of your own. The
  `chip` preset is there for a run whose working set you know lives in
  chip RAM, and models it as cached, which real chip RAM is not.

Off by default, so `--clock-mhz` numbers recorded before this existed
stay reproducible.

## `--sanitize`

Turns on shadow-memory checking of every guest memory access, to catch
heap bugs that would otherwise corrupt memory silently. Default: off.

`m68k-amigaos-gcc` has no `-fsanitize=address`, and MMU-based tools like
MuForce work at page granularity, so a one-byte overrun or a read just
past the end of an allocation is invisible to them. volamos can do
better because it *is* the allocator and every access already funnels
through one place.

```sh
volamos --sanitize fixtures/memtest overrun
```
```
overrun: writing 1 byte past a 32-byte block
sanitizer: 1 distinct violation(s):
  invalid 1-byte write at 0x00002ee0 (heap redzone) from PC 0x00002af6
```

What it catches:

- **Heap overruns and underruns**, in either direction and down to a
  single byte, by placing poisoned redzones either side of every
  `AllocMem`/`AllocVec`/`AllocPooled` block — including the padding
  between the size a program asked for and the 8-byte-rounded size it
  actually got.
- **Overruns through `CopyMem`/`CopyMemQuick`**, a `memcpy` routed through
  exec's `CopyMem` being the usual way a C program overflows a block: a copy
  whose destination runs into a redzone, a freed block or the area below the
  stack pointer is reported as one invalid write per run of bad bytes, and
  the bytes stay poisoned (a source that is bad is reported as a read, as
  before).
- **Use-after-free**, by poisoning a block on `FreeMem` and holding its
  address out of circulation in a free quarantine, so the bug doesn't
  hide behind an address that happens not to have been reused yet.
- **Bad buffers handed to library calls**, for free: host-side handlers
  write guest memory through the same checked path, so passing a
  too-small buffer to a `dos.library` call is caught without any
  per-function instrumentation.
- **Use-after-free and uninitialized reads through `exec.library`'s
  `Allocate`/`Deallocate`** too (issue #83) — which matters because a C
  program's `malloc` (under both libnix and newlib) takes a few big
  blocks via `AllocVec` and then sub-allocates from its own pool with
  `Allocate`, so most of a real C program's heap traffic goes through
  `Allocate`, not `AllocMem` directly. Unlike the `AllocMem` family,
  there are **no redzones here** — `Allocate` hands out memory from a
  pool the *guest* owns and walks with its own pointers, so volamos
  cannot grow a block without changing what the guest's own free-list
  walk sees. This means a single-byte overrun past the end of a
  `malloc`'d block (as opposed to a use-after-free, or a read of memory
  `malloc` never initialized) is not yet caught; see issue #83's "Tier
  2" for why that's a separate, bigger decision.

It also catches two classes of stack bug:

- **Accesses below the stack pointer** — reading or writing memory a
  program has already released, or running off the bottom of the live
  stack. Accesses within 64 bytes below the stack pointer are forgiven,
  because on m68k a push *writes* below the stack pointer by definition
  (`move.l d0,-(sp)` decrements as part of the store, and `MOVEM` can
  move 64 bytes at once), so a stricter rule reports every subroutine
  call any program makes. valgrind forgives the same window for the
  same reason.
- **Return-address corruption**, via a shadow call stack that records
  the address each `JSR`/`BSR` pushes and verifies it at the matching
  return:

  ```
  return address corrupted at stack slot 0x00fffff8: expected 0x00002ace, found 0x00002ada from PC 0x00002ad8
  ```

  This is stack-smash detection, and it is something valgrind does not
  offer. It stays quiet on the legitimate `move.l #target,-(sp)` + `rts`
  computed-jump idiom, which has no matching call, on `longjmp` returning
  through a slot a later call reused, and it survives `StackSwap` (a
  program moving to an entirely different stack).

Violations are reported to stderr after the run, deduplicated by
(PC, address, kind) with a hit count, and the guest is left to continue
— this is a detector, not an enforcer, so one run surfaces every bug
rather than dying at the first. A multi-byte access that straddles into
poisoned memory reports once, at the first offending byte, rather than
once per byte.

When the run reported any violation, volamos exits with status 99
instead of the program's own, so a test harness that only checks the
exit status fails the run. A program started with `System()` or
`Execute()` from inside the run still returns its own code to its
caller.

Under [`--gdbserver`](#-gdbserver-addrport), the first violation of
each site (each PC of the report) also stops the program in gdb, as
`SIGSEGV`, with the violation printed to stderr at that moment. The
access has happened: gdb shows the next instruction, usually on the
same source line, or the next one when the instruction was the last of
its line. Repeats of a site (a bad access in a loop) do not stop again,
and `continue` runs on; the report at exit and the exit status are the
same as without gdb. A new site still stops once the report holds its
maximum of 1000 entries, but the report then counts it only among the
suppressed violations.

!!! note "Verified against real software"
    `--sanitize` runs the real PhxAss assembler, real pLhA listing a
    102-file archive, and the real SAS/C 6.58 compiler with **zero**
    violations, and `sc`'s output object file is byte-identical to an
    unsanitized run's. Getting there took fixing several false-positive
    sources that unit tests could never have surfaced — a sanitizer that
    flags correct code is worse than no sanitizer, so if you do see a
    report from a program you believe is correct, it is worth filing.

!!! note "It forces the interpreter"
    `--sanitize` turns the JIT off even if `--jit` was also given. The
    JIT's fast path accesses guest memory through a raw pointer that
    bypasses the checks entirely, so the two cannot be combined — a
    sanitized JIT run would report a clean bill of health no matter what
    the program did. Expect a sanitized run to be slower accordingly.

## `--sanitize-uninit`

Adds reporting of **uninitialized reads** — memory that was allocated
but never written — on top of `--sanitize`, which it implies. Off by
default even when `--sanitize` is on.

```console
$ volamos --sanitize-uninit fixtures/memtest uninitpartial
uninitpartial: alloc 32 bytes, write offsets 0-15, read offset 20
sanitizer: 1 site(s), 1 violation(s):
  uninitialized 1-byte read at 0x00003154 from PC 0x00002c08
```

Detection is **byte-granular**: that example writes the first 16 bytes
of a 32-byte block and is still caught reading offset 20, so a partially
initialized structure is detected rather than being treated as
initialized because something in it was written. `AllocMem` with
`MEMF_CLEAR` is genuinely initialized memory and never reports.

!!! note "Why this is a separate flag"
    Uninitialized-read detection is the noisiest class in any
    sanitizer, and it is the one where legitimate patterns trip it: a
    whole-struct copy that includes padding bytes, or a table scan that
    touches never-used slots, are both real, correct code that reads
    bytes nobody wrote. valgrind ships suppression files precisely for
    this. Keeping `--sanitize` quiet by default is what makes it
    trustworthy, so this is opt-in.

    For calibration: with this flag, real pLhA listing a 102-file
    archive reports nothing at all, and the real PhxAss assembler
    reports 6 sites — of which one instruction walking a table accounts
    for 568 of the 574 individual violations.

## `--sanitize-lowmem`

Adds reporting of **NULL-pointer and low-memory accesses** on top of
`--sanitize`, which it implies: any data access the program makes into
addresses `0`–`0x3FF`, where the 68000 keeps its exception vector table
and where a NULL pointer (plus a small struct offset) lands. This is the
bug class [Enforcer](https://aminet.net/package/util/moni/Enforcer)
exists for, and the most common Amiga crash there is.

```console
$ volamos --sanitize-lowmem fixtures/accesstest null
null: longword write through a NULL pointer, then read at +8
sanitizer: 2 site(s), 3 violation(s):
  invalid 2-byte write at 0x00000000 (NULL pointer or small offset from one) from PC 0x000032f6
  invalid 2-byte write at 0x00000002 (NULL pointer or small offset from one) from PC 0x000032f6
  invalid 4-byte read at 0x00000008 (NULL pointer or small offset from one) from PC 0x000032fa
```

(A 68000 splits that longword store into two word stores, hence the two
2-byte entries at one PC; on a `--cpu 68020` or later it is a single
4-byte one.)

Run against Enforcer's own `LawBreaker` test program, it reports all
three of its deliberate low-memory writes, with the source line:

```console
$ volamos --sanitize-lowmem LawBreaker
volamos: Alert(0x35000000): AT_Recovery -- SubSysId=0x35 GeneralError=0x00 SpecificError=0x0000
sanitizer: 3 site(s), 3 violation(s):
  invalid 2-byte write at 0x00000000 (NULL pointer or small offset from one) from PC 0x00003274 (at lawbreaker.asm:149)
  invalid 1-byte write at 0x00000101 (exception vector table) from PC 0x00003282 (at lawbreaker.asm:153)
  invalid 4-byte write at 0x00000102 (exception vector table) from PC 0x0000328a (at lawbreaker.asm:155)
```

What is deliberately **not** reported:

- The `move.l 4.w,a6` that starts every program: a *longword read* of
  address 4 (`AbsExecBase`). A word read or any write there is still
  reported.
- Anything inside a `Supervisor()` routine, which owns the vector table
  (installing a vector there is what supervisor code is for).
- The CPU's own exception-vector fetch, and instruction fetches.
- Anything volamos's own library code does: only the emulated CPU's
  data accesses are checked.

!!! note "Why it is a separate flag"
    The guard covers the whole 68000 exception vector table, `0`–`0x3FF`:
    volamos keeps its own structures from `0x400` up, so everything below
    belongs to the program, as on a real Amiga. (Before that it stopped at
    `0x1FF`, because `version.library`'s node and `dos.library`'s jump
    table sat in the table's upper half and a program legitimately reads
    them; an early version that guarded all of `0`–`0x3FF` reported the
    stock Workbench 3.1 `C:Version`.)

    It is opt-in, like `--sanitize-uninit`, so that turning on
    `--sanitize` for heap bugs does not start reporting a new class of
    thing on upgrade. Swept across ~200 real programs (the amitools test
    corpus built with gcc, SAS/C and vbcc, on `--cpu 68000`, `68020` and
    `68040`; SAS/C's `sc`, `grep` and `diff`; two dozen real Workbench 3.1
    `C:` commands; PhxAss) it reported nothing except the one real
    `ExecBase` gap it found, since fixed.

## `--sanitize-wild`

Adds reporting of **wild-pointer accesses** on top of `--sanitize`, which
it implies: any data access to an address no memory backs. The access
still behaves as it always has — a read gives 0 and a write is dropped —
this only reports it, so a garbage pointer is diagnosed instead of
quietly reading zeroes.

```console
$ volamos --cpu 68020 --sanitize-wild fixtures/accesstest wild
wild: longword read through $AAAA4444
sanitizer: 1 site(s), 1 violation(s):
  invalid 4-byte read at 0xaaaa4444 (not backed by any memory) from PC 0x0000334a
```

The report says where the address landed, because they point at
different bugs:

| Address | Reported as |
| --- | --- |
| just past the end of a RAM region | `just past the end of RAM` |
| `$BF0000-$BFFFFF`, `$DC0000-$DFFFFF` | `hardware register window; no custom chips here` |
| `$E00000-$E7FFFF`, `$F80000-$FFFFFF` | `Kickstart ROM window; no ROM image here` |
| `$E80000-$EFFFFF` | `Zorro AutoConfig window; no expansion boards here` |
| anywhere else | `not backed by any memory` |

The hardware classes are worth a line of their own: volamos models no
custom chips, CIAs or ROM, so a program that reads `VHPOSR` for a random
seed or polls a CIA register is doing something it cannot honour, and this
tells you so instead of letting it read 0. On a `--cpu 68000` or `68010`
the address shows with its top byte dropped, because that is the 24-bit
bus the program actually ran on.

A multi-byte access that runs off the end of RAM is reported once, at the
first address that is not backed. Applies in supervisor routines too.

## `--sanitize-ignore-pc ADDR`

Suppresses violations reported at guest PC `ADDR` (decimal, or hex with
a `0x` prefix). Repeatable.

This is for silencing a site you have already looked at and decided is
not a bug, without needing a suppression file. Combined with the
report's per-PC grouping it makes a noisy program tractable:

```console
$ volamos --sanitize-uninit ... PhxAss ...
sanitizer: 6 site(s), 574 violation(s):
  ...
  PC 0x0000e14a: 568 uninitialized 4-byte reads, addresses 0x00038068-0x0003a3d8
  ...

$ volamos --sanitize-uninit --sanitize-ignore-pc 0xe14a ... PhxAss ...
sanitizer: 5 site(s), 6 violation(s):
  ...
```

Note the report groups by PC in general: a site with many violations
collapses to one line with a count and an address range, while a site
with only a few prints each violation in full. That is deliberate — one
instruction in a loop producing hundreds of near-identical lines is
noise, but a single violation's detail (for a corrupted return address,
the expected and actual addresses) is the whole diagnostic value and is
never collapsed away.

## Source locations in diagnostics

When a program carries debug information, volamos annotates sanitizer
violations with where in the source they happened, instead of only an
address:

```console
$ volamos --sanitize memtest overrun
sanitizer: 1 site(s), 1 violation(s):
  invalid 1-byte write at 0x000032a0 (heap redzone) from PC 0x00002b38 (at work:memtest.s:281)
```

Nothing needs enabling — it is used automatically when present. Two
sources are consulted, best first:

1. **`file:line`**, from a `HUNK_DEBUG` `LINE` block. Emitted by SAS/C
   when asked (`sc DEBUG=LINE`) and by PhxAss (`LINEDEBUG`).
2. **`symbol+offset`**, from the binary's `HUNK_SYMBOL` table, when
   there is no line coverage:

   ```
   return address corrupted at stack slot 0x00ffffe0: expected 0x00002b40,
     found 0x41414141 from PC 0x00002b10 (at ___main+0x3c)
   ```

The raw PC is always kept alongside, because that is what you need to
find the instruction in a disassembly.

The same goes for a PC in anything else the guest loaded with `LoadSeg`: a
command started with `System()`/`SystemTagList()` (when it runs as a process of
the same run, which includes any that redirect their output), a disk library or
device, a program the guest `LoadSeg`s itself. Its debug info is used as above, and the
image is named, `(at ___main+0x3c in C:Foo)`; with no debug info at all you get the
image, the hunk and the offset in it, `(at /path/to/redirchild hunk 0+0x1c4)`, which is
enough to find the instruction in that file. The image is the name the guest gave
`LoadSeg` (`LIBS:ari.library`, `DEVS:ahi.device`), or, for a command found through the
command path, its host path. It stays known after it is unloaded, since the report is
printed at exit (the newest 256 are kept, unloaded ones going first). Overlay
executables are not named.

!!! note "What each toolchain gives you"
    **m68k-amigaos-gcc** emits *stabs* debug info, which volamos does
    not decode, so `-g` alone does not produce `file:line` here. gcc
    binaries do carry a symbol table, though, so they get
    `symbol+offset` — the example above is a real gcc-built program.

    **SAS/C** and **PhxAss** produce `LINE` blocks when asked, and those
    give true `file:line`.

!!! warning "Two honest limits on attribution"
    **Line numbers point at statements, not instructions.** `LINE` data
    is sparse — one entry per source line — so a PC between two entries
    is reported against the earlier one. That is the right answer for
    "which statement", not "which instruction".

    **Symbol attribution is only as good as the symbol table.** `static`
    functions are not exported and so do not appear in `HUNK_SYMBOL` at
    all; a violation inside one is reported against the nearest
    preceding *exported* symbol, which can be a surprising name with a
    large offset. Prefer `file:line` where your toolchain can produce
    it.

## `--dirty-heap`

Fills every `AllocMem`/`AllocVec`/`AllocPooled` block allocated
**without** `MEMF_CLEAR` with the byte `0xA5`, instead of leaving it as
the zeros volamos's guest memory happens to start as.

```console
$ volamos fixtures/memtest zerodep
zerodep: read 0 -- took the zero path (this is the bug: it only works because the memory happened to be zero)

$ volamos --dirty-heap fixtures/memtest zerodep
zerodep: read non-zero -- took the garbage path
```

Real `AllocMem` without `MEMF_CLEAR` returns whatever debris was in
that memory — usually a previous allocation's leftovers. volamos's
memory starts zeroed, so a program that relies on uncleared memory
being zero works perfectly here while failing sporadically on real
hardware, depending on what ran before it. This flag makes that debris
real, so the bug shows up as a reproducible failure instead of hiding.

`MEMF_CLEAR` allocations are untouched: that is a documented guarantee
of zeroed memory, and a program that asks for it gets zeros whatever
debugging flags the host was given.

`0xA5` is the conventional debug poison, and it is chosen over `0x00`
or `0xFF` for two reasons: it is unmistakable in a memory dump, and
`0xA5A5A5A5` is an **odd** address — so a guest that reads it out of an
uninitialized field and dereferences it as a pointer takes an address
error on a 68000 immediately, rather than quietly reading somewhere
plausible. A bug that announces itself beats one that limps on.

!!! note "Independent of `--sanitize`"
    This flag **changes what the guest sees**, whereas everything under
    `--sanitize` only observes. That distinction is deliberate and
    worth keeping: `--sanitize` can be trusted not to alter a program's
    behaviour (the real SAS/C compiler's output object file is
    byte-identical under it), so a behaviour change does not belong
    inside it.

    The two compose, though — `--dirty-heap --sanitize-uninit` both
    fills the memory *and* reports the reads — and `--dirty-heap` works
    on its own as a plain bug-shaker, with no shadow map and no
    slowdown.

!!! warning "What it cannot see"
    Overflows *within* a stack frame — a 16-byte local overflowing into
    the local next to it — need compiler instrumentation to detect, and
    are invisible here for the same reason they're invisible to
    valgrind. Such corruption becomes visible only once it reaches
    something tracked: a return address, a heap redzone, or memory below
    the stack pointer.

    `AvailMem` also legitimately reports less free memory under
    `--sanitize`, because redzone and quarantined bytes genuinely aren't
    available.

## `--uae-debug`

Enables UAE's debug facilities. One flag turns on both mechanisms:
the [debug sprintf port](#the-debug-sprintf-port) at `0xBFFF00` and the
[`uaelib` debug-log trap](#the-uaelib-debug-log-trap) at `0xF0FF60`.

### The debug sprintf port

The **debug sprintf port** at `0xBFFF00` is the memory-mapped
debug channel WinUAE and amiberry expose when their `debug_mem` option
is on. A guest formats text using nothing but stores to that address (no
library call, no `dos.library`, works in code that has none of them
open), and the text is written to **stderr**, exactly as formatted: no
prefix, and no newline unless the format string has one.

```console
$ volamos --uae-debug prog
boot: stage=2 flags=$0000beef name=loader
```

Off by default, and CLI-only — it is not settable from `~/.volamos`/
`.volamos`, so a stale config file can't start diverting stores. With
the flag off, a store to `0xBFFF00` behaves exactly as it always did.
Nested `System()`/`Execute()`/`RunCommand()` programs inherit it.

### Protocol

All offsets are from `0xBFFF00`:

| Store | Effect |
|---|---|
| any size at `+0` | Push an argument (its value and width) on a 32-entry stack. Pushes beyond the 32nd are dropped. |
| **long** at `+4` | The value is a pointer to a NUL-terminated format string: format it with the pushed arguments, print it, and clear the stack. |
| **long** at `+8` | The value is a pointer to a `va_list`-style argument block in guest memory: from now on every format reads its arguments from there, packed with no padding (until the next push at `+0`). |

Byte and word stores to `+4`/`+8` are ignored. On a 68000/68010 a long
store is two word bus cycles and UAE sees (and latches) them as such, so
`+2`/`+6`/`+10` are routed too and a pair of `move.w` works the same as
one `move.l`; on a 68020 and later only the exact offsets `+0`/`+4`/`+8`
are routed. volamos picks this from `--cpu`.

### Format codes

`%%`, `%c`, `%s` (C string), `%b` (BSTR), `%p` (printed `$%08x`), and
`%x %X %d %i %u %o`, with the usual C flags (`-`, `+`, space, `#`, `0`),
width and precision between the `%` and the code.

!!! warning "Integers are 16 bits unless you say `l`"
    `%d` consumes a **16-bit** value and sign-extends it; `%x`/`%u`/`%o`
    zero-extend it. Print a 32-bit value with `%ld`/`%lx`/...; pointers
    for `%s`, `%b` and `%p` are always 32-bit. Forgetting the `l` prints
    the low half of the number — and with the `+8` argument block it
    also *misaligns every later argument*, because the block holds a
    2-byte slot for each plain integer and a 4-byte slot for each `l`
    one (and for each pointer).

An unknown or malformed directive (`%z`, `%*d`, ...) is printed
literally and a `volamos: uae-debug:` warning goes to stderr; a
directive with no argument left prints `0` (plus a warning). The
`%[CYCLES]x` form UAE offers is not supported (see below).

### Using it from a program

C, with the stack protocol (`DBG` is a `volatile` pointer so the
compiler can't merge or reorder the stores):

```c
#define DBG ((volatile unsigned long *)0xBFFF00)

static void dbg(const char *fmt) { DBG[1] = (unsigned long)fmt; }   /* +4 */

/* arguments are pushed in order, then the format prints them */
DBG[0] = stage;                      /* %d  (16-bit)  */
DBG[0] = flags;                      /* %lx (32-bit)  */
DBG[0] = (unsigned long)name;        /* %s            */
dbg("boot: stage=%d flags=$%08lx name=%s\n");
```

(On a 68000 the compiler emits a `move.l` and volamos splits it into
the word pair, so the same code works on every `--cpu`.) 68000
assembly:

```
        move.l  #$FFFE,$BFFF00      ; push a value (prints as -2 with %d)
        move.l  #msg,$BFFF04        ; print "n=%d\n"
        ...
msg:    dc.b    "n=%d",10,0
```

Or collect the arguments in memory and use the `+8` form — handy for a
logging helper that already has a `va_list`-style block:

```
        move.l  #args,$BFFF08       ; switch to memory arguments
        move.l  #msg,$BFFF04        ; msg = "n=%d name=%s\n"
        rts
args:   dc.w    5                   ; %d  (2 bytes)
        dc.l    name                ; %s  (4 bytes)
```

### What it does to the run

- **Works with any memory map.** The port is intercepted on the CPU's
  store path *before* any memory lookup, so it is there whether or not
  `0xBFFF00` is RAM (it is not, in the default memory map, where it is
  CIA space; it is with `--ram 16M`). A claimed store never reaches
  memory.
- **The JIT is off.** The trace JIT writes guest memory through a raw
  pointer that would bypass the port, so `--uae-debug` forces
  `--no-jit` — silently overriding an explicit `--jit`, exactly as
  [`--sanitize`](#-sanitize) does. It can be combined with
  `--clock-mhz`.
- **The 12 bytes are kept out of the guest heap.** When `0xBFFF00` lies
  inside RAM (a `--ram` of 12 MiB or more), `AllocMem` and friends
  will never hand out an address in `0xBFFF00..0xBFFF0C`, so `AvailMem`
  reports 12 bytes less (and `MEMF_LARGEST` the larger of the two pieces
  on either side). If the program image or the stack already covers
  that range (e.g. `--ram 16M --stack 8M`) the run refuses to start
  with an error rather than corrupt memory — use a bigger `--ram` or a
  smaller `--stack`.
- **`--sanitize` is not bothered.** Stores to the port are legitimate
  device accesses and are never reported. Format strings and `%s`/`%b`
  arguments are read through the checked path, so passing a pointer to
  freed or out-of-bounds memory *is* reported.
- **Reads are not intercepted** (the port is write-only in UAE too): a
  read of `0xBFFF00..` returns whatever is in memory there.
- **Bounded.** Strings are read up to 4095 bytes (an unmapped byte
  ends one), and one message is at most 4095 bytes; nothing the guest
  stores can hang or crash volamos.

!!! note "Differences from UAE"
    volamos mirrors UAE's protocol, including its quirks, with these
    exceptions: missing arguments read as `0` (UAE prints whatever stale
    values earlier messages left on its stack); malformed directives
    are printed literally with a warning (UAE passes them to the host
    `printf`); `%[CYCLES]x` — which prints emulated cycles since the
    previous message — prints nothing and warns, as volamos has no
    cycle counter on this path; on a 68000 the `+8` pair uses the full
    combined pointer (UAE keeps only its low word).

### The `uaelib` debug-log trap

UAE also exposes a *function*: a call to the address `0xF0FF60` enters
its `uaelib` demultiplexer. volamos implements one mode of it, **mode
86**, which logs a string — the call the vscode-amiga-debug toolchain
uses. It is declared in amiberry's `uae_pragmas.h` as a C varargs
function, so from C:

```c
static int (*calltrap)(int arg0, ...) = (int (*)(int arg0, ...))0xF0FF60;

calltrap(86, "reached stage 2");
```

writes this line to **stderr** and returns `1`:

```console
$ volamos --uae-debug prog
DBG: reached stage 2
```

The convention is the plain C stack one, as in UAE: on entry `4(sp)`
is the mode and `8(sp)` the string pointer (more arguments follow at
`12(sp)`, ...); the result is returned in `D0` and the caller pops the
arguments. In assembly:

```
        pea     msg
        move.l  #86,-(sp)
        jsr     $F0FF60
        addq.l  #8,sp               ; D0 = 1
        ...
msg:    dc.b    "reached stage 2",0
```

- **Bad pointers return `0`** and log nothing: a pointer outside RAM.
  Like UAE, address `0` counts as valid and is read as a string (in
  volamos that is the start of the trap table, so a NULL pointer logs
  meaningless bytes rather than failing). Strings are read through the
  checked path up to 4095 bytes.
- **Other modes return `0` and warn.** Any mode other than 86 returns 0
  — what "not supported" looks like to a program probing for UAE — and
  prints one `volamos: uae-debug: unsupported uaelib mode N ...` line
  to stderr, once per distinct mode, so the probe is visible.
- **Works with any memory map.** The trap lives at `0xF0FF60`, a code
  address that is ROM space on a UAE machine and so not RAM in the
  default memory map; volamos maps its two bytes separately, so it is
  there whatever the RAM sizes. (Before the memory map existed it needed
  `--ram` of at least 16 MiB.) Works on every `--cpu`, including the
  24-bit 68000/68010.
- **Heap and stack.** The two bytes of the trap opcode are kept out of
  the guest heap; if the program image or the stack covers
  `0xF0FF60` (only possible with a `--ram` of 16 MiB, where that
  address is RAM; e.g. `--ram 16M --stack 1M`) the run refuses to
  start with an error.
- **JIT and `--sanitize`.** As above, the flag as a whole forces
  `--no-jit`. The trap's own opcode is never a `--sanitize` violation;
  the string is read through the checked path, so a pointer into freed
  memory *is* reported.
- Nested programs inherit it, and with the flag off nothing is planted:
  a `jsr` to `0xF0FF60` behaves as it always did.

## `--emu68-debug`

Enables **Emu68's debug byte port**. Emu68 (the PiStorm JIT) treats a
**byte-sized store to the absolute address `0xDEADBEEF`** as "print this
character" on its debug console; its own `kprintf` is built on it, so
software written for PiStorm often emits text this way. With the flag,
that byte is written to **stderr**, raw and exactly as stored — no
newline, no prefix, nothing buffered.

```console
$ volamos --emu68-debug --cpu 68020 prog
Hi
```

Off by default, and CLI-only — it is not settable from `~/.volamos`/
`.volamos`, so a stale config file can't start diverting stores. With
the flag off, a store to `0xDEADBEEF` behaves exactly as it always did
(a silently dropped out-of-range write). Nested `System()`/`Execute()`/
`RunCommand()` programs inherit it.

!!! warning "Needs a 32-bit CPU: use `--cpu 68020` or later"
    The 68000 and 68010 have a 24-bit address bus, and the CPU core
    presents `0xDEADBEEF` to memory as `0x00ADBEEF`, so the port never
    triggers there. Emu68 itself only targets 32-bit CPUs. Since
    `--cpu` defaults to 68000, `--emu68-debug` alone prints nothing —
    volamos prints a one-line warning to stderr at startup saying so
    rather than refusing to run.

- **Byte stores only.** Word and long stores to `0xDEADBEEF` are not
  special in Emu68 and are not here either; they fall through exactly as
  without the flag. Loads are not intercepted.
- **The address is fixed.** Emu68 also publishes it in its device tree
  for future discovery; volamos has no device tree.
- **The JIT is off.** Like [`--uae-debug`](#-uae-debug) and
  [`--sanitize`](#-sanitize), the flag forces `--no-jit` (silently
  overriding `--jit`), since the JIT's raw-pointer stores would bypass
  the port.
- **Works at any `--ram`.** The store is intercepted before any memory
  lookup. A `--ram` large enough to cover `0xDEADBEEF` (about 3.5 GiB)
  has that one byte kept out of the guest heap.
- **`--sanitize` is not bothered.** Stores to the port are never
  reported.
- **Combinable with [`--uae-debug`](#-uae-debug)**, which is a
  different mechanism (formatted text through stores to `0xBFFF00`); the
  two ports are independent.

### Using it from a program

```c
static void dbg_putc(char c) { *(volatile unsigned char *)0xDEADBEEF = c; }

static void dbg_puts(const char *s) { while (*s) dbg_putc(*s++); }
```

or in assembly:

```
        move.b  #'H',$DEADBEEF
        move.b  #'i',$DEADBEEF
        move.b  #10,$DEADBEEF
```

run with `volamos --emu68-debug --cpu 68020 prog`. Use `volatile` so the
compiler cannot merge or drop the stores.

## `--audio`

Plays the program's audio through the **host's audio device** (the default
output), in real time, through the built-in AHI driver `volamos.audio`
(see [`--audio-wav`](#-audio-wav-file), which describes the driver and the
mode it offers, and works the same with this flag). Off by default.

```sh
volamos --audio --cpu 68030 --jit ari-or-an-ahi-program
```

- **Needs a volamos built with the `host-audio` feature** (`cargo build --release
  --features host-audio`; see [Building from source](Building-from-Source.md)). The release
  binaries are built without it, to keep them free of an audio library; there `--audio` is
  an error that says so.
- **Cannot be combined with [`--clock-mhz`](#-clock-mhz-n):** the device plays in real time
  and emulated time does not. Use `--audio-wav` for a reproducible capture.
- **The rate and channels are the device's.** The driver mixes at the rate the program chose
  (8000 to 48000 Hz); volamos resamples linearly to the device's rate and plays the two
  channels on its first two (a mono device gets both mixed). Playback starts once 50 ms of
  audio is buffered and the buffer holds half a second.
- **Underruns and overruns** are reported at exit, and in [`--report-json`](#-report-json-file)'s
  `audio` section: an *underrun* is the device wanting audio the program had not produced yet
  (silence is played, and counted once per run of missing frames, with the frames), an
  *overrun* is the program producing more than the buffer holds (the new frames are dropped).
  Running dry once the program has stopped is the end of the audio, not an underrun. The
  usual cause of underruns is a host too slow for the program's own mixing: try
  [`--jit`](#-jit) or a release build.
- **With `--audio-wav` as well,** the same audio also goes to the file.
- If the device cannot be opened (none, or it is busy), volamos says so at once and the
  program runs on without sound.

## `--audio-wav FILE`

Plays the program's audio into a WAV file, through a built-in AHI audio
driver, `volamos.audio`. The file is 16-bit stereo PCM at the rate AHI picked
(8000, 11025, 16000, 22050, 32000, 44100 or 48000 Hz; the driver rounds what is
asked for to the nearest), and is a valid WAV file even if the run is killed (its
sizes are brought up to date every second of audio). Off by default: without the
flag there is no driver and no audio mode.

```sh
volamos --audio-wav out.wav --clock-mhz 25 --cpu 68020 ari-or-an-ahi-program
```

With the flag, `OpenLibrary("DEVS:AHI/volamos.audio")` (or `AHI/volamos.audio`,
or `volamos.audio`) opens the driver, and a mode file `DEVS:AudioModes/VOLAMOS`
appears, naming it and offering one mode, 16-bit stereo, audio ID `0x00490001`.
That is what a program that hosts AHI drivers, such as
[ARI](https://github.com/sidick/ari) with `OUTPUT=ahi:0x00490001`, needs; see
[Supported libraries](Supported-Libraries.md#volamosaudio-the-ahi-driver) for
what the driver does. A `DEVS:AudioModes` directory of your own is merged with
the generated one: the mode file is found by its path in it, and directory
listings (`List`, `Examine`/`ExNext`, `ExAll`, pattern matching) of a directory
locked as `DEVS:AudioModes` show `VOLAMOS` beside your files. A real file there of
the same name wins. Only the `DEVS:` spelling is covered: a lock on the same
directory as `SYS:Devs/AudioModes` (or reached from `SYS:Devs` with `CurrentDir`)
lists your files alone, though the mode file is still found by its `DEVS:` path.

**Reproducible captures.** With [`--clock-mhz`](#-clock-mhz-n) the driver's passes
are paced by emulated time, so the same program with the same options gives the
same file, however fast the host is; without it they follow the host's clock,
the way real hardware would. At exit volamos prints what was played:

```console
volamos: audio: 50 passes, 22050 frames at 44100 Hz (0.500 s) into out.wav; 1 skipped, 0 late
```

`skipped` counts passes the program's pre-timer asked to skip (they are
silent), and `late` passes that came more than a period after they were due.
Only the top-level program has audio, not programs it starts with `System()` or
`Execute()`. CLI-only (there is no config-file key). With [`--audio`](#-audio) the same
audio also plays through the host's audio device.

## `--audio-stems DIR`

Like [`--audio-wav`](#-audio-wav-file) (it makes the same driver and mode file
available), but writes stem files into `DIR`, created if needed, the way
Copperline does:

- `master.wav`: everything the driver played;
- `source-1.wav`, `source-2.wav`, ...: one per time the driver was started
  (`AHIsub_Start` after an `AHIsub_AllocAudio`), at most 64.

Every file is as long as the master and lined up with it. A source's file is
silent wherever the master holds another source's audio, so the sources sum to
the master. A program that starts the driver once, as most do, gets
`source-1.wav` equal to `master.wav`. Only the files this run writes are
touched: leftover `source-N.wav` files from an earlier run in the same `DIR`
are not removed. The files are at the rate of the first start; a later start
at a different rate is played at that first rate, as it is for `--audio-wav`.

```sh
volamos --audio-stems stems/ --clock-mhz 25 --cpu 68020 ari-or-an-ahi-program
```

A source is a start of the driver, not a channel: `ahi.device` mixes a
program's channels before the driver sees them, so volamos has no per-channel
audio to write (Copperline's `--audio-stems-mode channel` has no counterpart).
It combines with `--audio` and `--audio-wav`. CLI-only.

## `--stack-report`

Tracks the lowest `A7` ever reached on each distinct stack region the
guest runs on, and prints bytes-used-of-total for each at exit. Default:
off.

```sh
volamos --stack-report fixtures/hello
```
```
Hello from volamos
volamos: stack at 0x00ff0000 (task 0x00002ca4): 8/65536 bytes used (0.0%)
```

Checked at the same trap-dispatch-boundary granularity as the
stack-overflow check (volamos fails loudly on `--stack NNN` being too
small — see [`--stack SIZE`](#-stack-size)): a tight loop that recurses
deep without ever making a library call won't have its true deepest
point observed until its next trap, if any. This means `--stack-report`
can under-report how close a run came to overflowing, but never
over-report it.

A `CreateNewProc`'d task gets its own line, and a task that `StackSwap`s
onto a second stack gets a separate line for that stack too — usage on
one stack says nothing about usage on another, so they're never summed
together. Printed to stderr, like every other instrumentation flag's
exit report, so it never mixes into the guest program's own stdout
output.

## `--report-json FILE`

Writes one JSON document to `FILE` when the run ends: how it ended, what
the sanitizer found, stack and `--clock-mhz` figures, and the
configuration the run used. It is for a harness that wants the numbers
without scraping the text on stderr, which is free to change between
releases and shares the stream with the guest's own stderr. The text
reports are still printed. CLI-only, like the other instrumentation
flags: a stale `.volamos` should not be able to turn it on.

```sh
volamos --sanitize-lowmem --clock-mhz 25 --report-json run.json fixtures/hello
```

The file starts with `schema_version`, which is `1` and changes only when
a field changes meaning or goes away; a field that is only added keeps
it, so a reader should ignore names it does not know. Sections for
something that was not asked for are `null`, never missing.

| Field | Contents |
| --- | --- |
| `schema_version`, `volamos_version` | The format's version and the volamos that wrote it |
| `outcome.reason` | How the run ended, from the table below |
| `outcome.message` | The `volamos: …` diagnostic for `runtime_error` and `config_error`, else `null` |
| `outcome.exit_code` | The status volamos exits with, as [Exit codes](#exit-codes) describes |
| `outcome.guest_exit_code` | What the guest returned, before `97`/`99` replaced it; `null` if it never returned one |
| `outcome.wall_seconds` | Host time the run took, from the start of option handling; the emulated time is `clock.emulated_seconds` |
| `outcome.detail` | Where and why a run stopped, else `null`; see below |
| `config` | The effective configuration, after the command line, config files and defaults are merged: `program`, `cpu`, `fpu`, `jit`, `ram_size`, `stack_size`, `memory_map` (each region's `kind`, `base` and `size`), `clock_mhz`, `cache`, `mem_wait` (the cost of all memory in clocks, and `regions`: for each class given its own cost, `read_clocks`, `write_clocks` and `cached`, which says whether they are per line or, when false, per access), `sanitize` (`enabled`, `uninit`, `low_memory`, `wild`), `stack_report`, `timeout_seconds`, `max_instructions`, `date`, `workbench`, `shell`, `gdbserver`. `null` for a run refused before it had one |
| `sanitizer` | `null` without [`--sanitize`](#-sanitize); see below |
| `stack` | `null` without `--stack-report`, else a list of the regions: `lower`, `task`, `bytes_used`, `bytes_total` (an empty list when no library call was ever dispatched) |
| `clock` | `null` without [`--clock-mhz`](#-clock-mhz-n), else `cycles`, `clock_hz`, `emulated_seconds`, `instructions`, `bus_reads`, `bus_writes`, `mem_timing` (the [`--mem-wait`](#-mem-wait-spec) cache figures: `data_reads`, `line_fills`, `line_hits`, `writes`, `dirty_line_writebacks`; `null` when there was nothing to report) and `native_calls` (`total`, `copy_mem_bytes`, and `by_function`: each `function` with its `calls`) |
| `audio` | `null` without [`--audio`](#-audio), [`--audio-wav`](#-audio-wav-file) or [`--audio-stems`](#-audio-stems-dir), else `sink` (`wav`, `host` or `wav+host`), `file` (`null` without `--audio-wav`), `stems_dir` (`null` without `--audio-stems`), `rate`, `passes`, `frames`, `skipped_passes`, `late_passes`, `format_errors`, `underruns`, `underrun_frames`, `overruns`, `overrun_frames` (all 0 for a file) and `error` (the sink's failure, else `null`) |

`outcome.reason` is one of:

| `reason` | Meaning | `exit_code` |
| --- | --- | --- |
| `normal` | The guest returned | its own |
| `cold_reboot` | The guest called `ColdReboot`, which ended the run (see [Exit codes](#exit-codes)); with `--sanitize` violations it is `sanitizer`, as for any run | `0` |
| `sanitizer` | [`--sanitize`](#-sanitize) reported violations | `99` |
| `limit` | [`--timeout` or `--max-instructions`](#-timeout-seconds-max-instructions-n) stopped it | `97` |
| `runtime_error` | volamos could not carry the run through | `98` |
| `config_error` | A config file or the options were refused before the run | `98` |
| `forced` | The process was ended from outside: `SIGTERM`, a second Ctrl-C, or `--timeout` on a guest blocked in a host call | `128` + the signal, or `97` |

`outcome.detail` says more for three ways a run ends, each with `pc` and
`location` (`file:line` or `symbol+offset` when the program's debug info
or symbols give one, else `null`):

- a `limit` stop has `limit` (`instructions` or `timeout`) and the
  `instructions` retired so far;
- a `runtime_error` from a library call volamos does not implement has
  `failure` `unimplemented_call`, the trapping `opcode`, and `candidates`:
  each a `library`, a `function` and the `offset` of the call. One
  candidate with a `function` is a call to a named function in a known
  library, so a harness sweeping many programs can group its failures by
  `library` and `function` without parsing the message. When the address
  names no function, the candidates are the library bases it was near,
  with `function` `null`;
- a `runtime_error` from an instruction the CPU could not run (an illegal
  one, say) has `failure` `unexpected_stop` and the CPU's `reason`.

The `sanitizer` section has `detectors` (which of `uninit`, `low_memory`
and `wild` were on), a `total`, a `by_class` object and the `list` of
findings. Counts come three ways: `sites` is distinct program counters,
as the text report's "site(s)"; `findings` is distinct `(pc, address,
kind)` records, the entries of `list`; `violations` is how often they
happened. The sanitizer logs at most 1000 distinct findings: past that the
counts and `list` hold the logged ones only, and `suppressed` is how many
further violations were seen and dropped (`0` when none were).
`by_class` has the same three counts for each detector, always
all five, so a count of zero is `0` and not a missing key:

| Class | Detector |
| --- | --- |
| `heap` | Reads and writes of redzones, freed memory and below the stack pointer (`--sanitize`) |
| `uninit` | Reads of memory never written ([`--sanitize-uninit`](#-sanitize-uninit)) |
| `return_address` | A corrupted return address |
| `low_memory` | The NULL page and exception vector table ([`--sanitize-lowmem`](#-sanitize-lowmem)) |
| `wild` | Addresses no memory backs ([`--sanitize-wild`](#-sanitize-wild)) |

Each entry of `list` has `class`, `kind` (`invalid_read`, `invalid_write`,
`uninit_read` or `return_address_corrupted`), `pc`, `location` (`file:line`
or `symbol+offset` when the program's debug info or symbols give one,
else `null`), `address`, `size`, `hits`, and `site` and `reason` when they
apply (`null_pointer`, `vector_table`, `unmapped`, … and `redzone`,
`freed`, …). Addresses are numbers, not hex strings.

```sh
jq '.sanitizer.by_class.low_memory.violations' run.json
```

The file is written however the run ends once the command line has been
understood: after a normal run, after one that fails, and when the
process is ended by `SIGTERM`, a second Ctrl-C, or `--timeout` on a guest
that is blocked in a host call. A run ended that way has only `outcome`
and `config`, because the guest is still running and its state is not
safe to read: `sanitizer`, `stack` and `clock` are `null`. A report that
cannot be written (a directory that does not exist, say) is a note on
stderr and never changes the run's exit status.

Only the top-level program is reported. A program it starts with
`System()` or `Execute()` runs in its own runtime, and its sanitizer
findings, stack use and cycles are not in the file (its output and
status reach the parent as they always did).

## `--profile FILE`

Writes a profile of the run to `FILE`, in the
[callgrind](https://valgrind.org/docs/manual/cl-format.html) format that
`kcachegrind`, `qcachegrind` and `callgrind_annotate` read: the
instructions executed per function and source line, as self cost and
inclusive of the calls it made, and the call graph. A table of the
heaviest functions is printed to stderr as well. CLI-only, like the other
instrumentation flags.

```sh
volamos --clock-mhz 25 --profile prof.cg fixtures/proftest
callgrind_annotate prof.cg      # or: kcachegrind prof.cg
```
```
volamos: profile: 27 instructions, 304 cycles, by function (cycles):
volamos:    self%         self    inclusive    calls  function
volamos:    42.8%          130          304        1  start
volamos:    37.5%          114          174        3  func_a
volamos:    19.7%           60           60        3  func_b
```

- **Cycles need `--clock-mhz`.** Without it the file counts instructions
  only (`events: Instructions`) and the table says so; with it every cost
  carries cycles as well (`events: Instructions Cycles`), which include
  the [`--cache`](#-cache) and [`--mem-wait`](#-mem-wait-spec) charges,
  and the self costs add up to the total in the
  [`--clock-mhz`](#-clock-mhz-n) exit report.
- **Names.** Functions are named by the program's `HUNK_SYMBOL` entries,
  and lines come from its `LINE` debug info (SAS/C `DEBUG=LINE`, an
  assembler's line-debug option). A call into code with no symbol before it
  is named `hunk<N>+0x<offset>`, so a binary with no debug hunks at all can
  still be profiled by hunk and offset. A gcc build has symbols but no
  `LINE` blocks, so its costs are per function, with line `0`.
- **Library calls.** The library handlers run in no emulated time, so
  their work is in neither column. The table ends with how many calls each
  served, the way the `--clock-mhz` exit report does:
  `1 library calls, in no emulated time: dos.library/PutStr x1`.
- **Inclusive cost** follows `JSR`/`BSR` and the returns that undo them by
  the stack pointer, so a return that skips frames closes them all.
  A recursive function's inclusive cost counts each outermost call once.
  One call stack serves the whole run: tasks started with `CreateNewProc`
  switch on the same CPU, so a profile of a multitasking guest mixes their
  inclusive costs.
- **Speed.** It sees every instruction on its own, as
  [`--sanitize`](#-sanitize) does, so [`--jit`](#-jit-no-jit) is ignored
  while it runs. The bookkeeping is the cost: a tight loop took 3.1 s
  against 2.5 s for a default run, about a quarter longer. A run without
  the flag is unaffected.
- Only the top-level program is profiled, not programs it starts with
  `System()` or `Execute()`, and an overlay executable is not supported.

## `--coverage FILE`

Writes the source lines the run executed to `FILE`, as [lcov](https://github.com/linux-test-project/lcov)
`.info`: for every line the program's `LINE` debug info names, how many
times its code was entered, with `0` for the lines that never ran. It is
for a 68k test suite run under volamos that wants a coverage report
(`genhtml` reads it).

```sh
volamos --coverage cov.info fixtures/proftest
```
```
TN:
SF:WORK:proftest.s
DA:10,1
DA:11,3
...
LF:11
LH:11
end_of_record
```

- **`LINE` info is needed.** A binary without it (gcc builds carry symbols
  but not lines) has nothing to report: volamos says so and writes an empty
  file. The file names are the ones the debug info records, such as the
  Amiga path `WORK:proftest.s`, not host paths.
- **A line's count** is how many times the first instruction of each piece
  of code the info assigns to the line ran, summed when a line has several
  (a loop's test and its body). It is a count of entries into the line, not
  of instructions.
- Like `--profile`, it runs one instruction at a time with the JIT off, and
  covers only the top-level program. The two can be given together.

## `--geiger-profile FILE`, `--geiger-rate HZ`

Writes the run's samples to `FILE` in the profile format of
[Geiger](https://github.com/tinic/geiger), a sampling profiler for real
Amigas, so that its `geiger-report` reads a volamos run: an interactive
flame graph, callers and callees, C source lines and 68k disassembly, a
`--diff` between two runs, or JSON for scripts. Needs
[`--clock-mhz`](#-clock-mhz-n), since a sample is taken every
`clock / rate` cycles of emulated time, and `--geiger-rate` (1 to 20000,
default 1000, the rate Geiger samples at) says how many a second. CLI-only,
like the other instrumentation flags.

```sh
volamos --cpu 68040 --clock-mhz 25 --geiger-profile run.prof ./mytool args
python3 geiger-report run.prof --exe ./mytool --map mytool.map --objdir build --html run.html
```
```
volamos: --geiger-profile: 13071 samples at 1000 Hz of emulated time
```

`geiger-report` takes the same options for a volamos profile as for one from
a machine (pass the executable with `--exe`; a map and the object files for
a gcc build's static functions and source lines). A run of Geiger's own
proof, `geigerchain` with `--expect-stack`, ends `stacks: PASS` on one.

- **What a sample is.** The instruction running at that moment of emulated
  time, so a long instruction is sampled as often as its cycles say, and the
  shares converge on the exact costs of [`--profile`](#-profile-file). A run
  shorter than one sample period is written empty and says so; raise
  `--geiger-rate`. Samples are periodic, as Geiger's are, so a loop whose
  length divides the period can be sampled at one point of it.
- **The call stack is exact**, the return address of each open call,
  innermost first, up to 64 deep (a deeper one loses its outermost callers,
  and volamos says so), and does not depend on the program's frame pointers
  or on how it was built.
- **The period is a whole number of cycles**, `clock / rate` rounded down,
  so the rate in the file is nominal: 7.09379 MHz at 1000 Hz samples every
  7093 cycles, about 0.01% faster.
- **What is made up.** The beam position a sample carries is worked out from
  the cycle count as a PAL machine's would run; the interrupt level, audio
  channel and Exec version (Kickstart 3.1's 40) are Geiger's own; the CPU is
  the `--cpu` asked for (`AttnFlags` says so, and a 68000 has no exception
  frame format to check); there is one task, the program.
- **What is missing.** Time in the library handlers is not sampled, because
  they run in no emulated time, so the profile has none of Kickstart in it
  where a real run shows `exec.library` and `dos.library`. Only the
  top-level program is sampled, and an overlay executable is not supported.
- The file ends at 8 000 000 samples, and says so in its header (Geiger's
  `OVERFLOW`) and on stderr.

## `--gdbserver [ADDR:]PORT`

Debugs the program with **gdb**. volamos loads the program, then waits
for a debugger to connect on TCP port `PORT` before the program's first
instruction runs. The address it listens on is printed to stderr;
`--gdbserver 0` picks a free port.

`PORT` alone, or `:PORT`, listens on the loopback interface,
`127.0.0.1`, which only programs on the same machine can reach. `ADDR:PORT` names another
interface, as an IP address or a host name (its IPv4 address, if it has
one): `--gdbserver 0.0.0.0:2345`
listens on all of them, which is what a container needs for a gdb
outside it. Anyone who can reach the
port can read and modify the program's memory, so other interfaces must
be requested explicitly.

Build the program with `-g`, start it in one terminal:

```console
$ volamos --gdbserver 2345 hello
volamos: gdbserver: waiting for gdb on 127.0.0.1:2345
```

and attach a gdb that reads hunk executables, such as the
`m68k-amigaos-gdb` of [m68k-amigaos-gcc](https://github.com/AmigaPorts/m68k-amigaos-gcc),
in another terminal, with the same file for its symbols:

```console
$ m68k-amigaos-gdb hello
(gdb) target remote :2345
0x00003604 in start ()
(gdb) break triple
Breakpoint 1 at 0x36e0: file hello.c, line 11.
(gdb) continue
Breakpoint 1, triple (n=1) at hello.c:11
11	    uninitialized += n;
(gdb) bt
#0  triple (n=1) at hello.c:11
#1  0x00003746 in main () at hello.c:20
(gdb) print initialized
$1 = 42
(gdb) finish
Value returned is $2 = 3
(gdb) next
21	        printf("i=%d total=%d\n", i, total);
```

Supported:

- **Registers and memory.** Read and write D0-D7, A0-A7, SR, PC and, with
  [`--fpu`](#-fpu-no-fpu), the FPU registers; read and write guest
  memory. gdb's accesses are not [`--sanitize`](#-sanitize) events, and
  a byte gdb has written counts as initialized. The sanitizer's stack
  tracking does not follow a PC or SP changed from gdb: after `return`,
  `jump` or a function call from gdb (`print f()`), `--sanitize` can
  report violations the program did not commit.
- **Breakpoints.** At any address, in the program or in a library loaded
  from disk. Guest code is not patched: volamos compares the program
  counter against the breakpoint list as it runs, so a breakpoint
  works in code shared by several tasks and in code that runs under
  `Forbid()`.
- **Stepping.** By instruction (`stepi`) and by source line (`step`,
  `next`, `finish`). A library function that volamos implements is a
  single instruction: `stepi` on a `jsr -30(a6)` lands on the library's
  vector, and the next `stepi` runs the whole function and lands on the
  instruction after the `jsr`. Stepping never enters volamos's own code.
  A library loaded from disk is 68k code like the program's, and `stepi`
  follows a call into it.
- **Interrupting.** Ctrl-C in gdb stops a running program. A program
  blocked inside a library call (reading the console, `Wait()`) stops
  when the call returns.
- **Finding code.** `monitor segments` lists the address of every hunk
  of the program and of each library loaded from disk:

    ```console
    (gdb) monitor segments
    program:
      code  0x00003604  1696 bytes
      data  0x00003ca4  56 bytes
      bss   0x00003cdc  48 bytes
    libnix4.library:
      0     0x00200230  185220 bytes
      1     0x0022d5bc  30448 bytes
    ```

    gdb relocates the program's symbols itself, for the first code,
    data and BSS hunk. It has no information about further hunks of a
    kind, or about libraries: subtract a library hunk's address from an
    address in it to get an offset that `m68k-amigaos-objdump -d` or
    `nm` can resolve.
- **SAS/C and PhxAss programs.** A program built with SAS/C
  (`DEBUG=LINE` or more) or assembled with `LINEDEBUG` carries its line
  numbers in `LINE` debug hunks, which gdb does not read. volamos
  gives gdb the program's symbols over the debugging connection, built
  from those hunks, so gdb needs no file and no script:

    ```console
    $ m68k-amigaos-gdb
    (gdb) target remote :2345
    Reading symbols from target:/volamos/program.elf...
    (gdb) break prog.c:25
    Breakpoint 1 at 0x3a2e: file prog.c, line 25.
    (gdb) continue
    Breakpoint 1, main () at prog.c:25
    ```

    Breakpoints by line and by function, `step`, `next`, `backtrace` and
    `list` work. SAS/C built with `DEBUG=SYMBOL` or `FULL` adds the
    functions (`static` ones included), their parameters and locals
    (`info args`, `info locals`, `print`, `up`, `down`, `finish`), the
    global and file-scope `static` variables (`print`, `set var`), and
    their types: the basic types, `void`, pointers and arrays to any depth,
    structures, unions, bit-fields, enumerations, pointers to functions
    and typedefs, which may be members of each other, and the `static`s
    declared in a function, with the structures, unions, enumerations and
    typedefs it declares, and the variables of its blocks (`{ ... }`), which
    gdb shows only while the program is inside them. gdb opens the source on the host: a name such as
    `WORK:src/prog.c` is looked up as the program would, through its
    [volumes and assigns](Volumes-and-Assigns.md), so give
    [`-V`](#-v-volume-namehostdir) the volume the program was built on.
    The format is described in [SAS/C Debug Information](SAS-C-Debug-Format.md).

    **The link map.** The linker's map file says where every module's data and
    BSS are, so a module's `static`s are placed whether or not it exports
    anything. Ask for the map when linking, and keep it next to the program:
    volamos reads `prog.map` for `prog` (or `prog` with its extension changed
    to `.map`).

    - With `sc`, add `MAP` to the command line:
      `sc prog.c DEBUG=FULL LINK ADDSYM MAP`. `sc` writes `MAP prog.map,h`
      into the link file it builds and `slink` writes `prog.map`. Under
      `smake`, put `MAP` in the `sc` command of the smakefile (or in its
      `CFLAGS`).
    - With `slink` directly, add a line to the link file (the `WITH` file):
      `MAP prog.map H`. Only the hunk section, `H`, is read; the other
      sections (`S` symbols, `X` cross-reference) can be added or left out.

    The map is used only if it is the map of this very program: the size of
    each hunk in it must be the executable's, and a module's row must have the
    module's code size, so one left from an earlier link is ignored and
    `--gdbserver` falls back to the symbols. It says which on stderr, after the
    line with the address (`volamos: gdbserver: using the link map prog.map`, or
    `ignoring prog.map: ...`). Link the program again, and the map again,
    together. A module the map does not list, lists twice (two long file names
    that are cut off alike in the map's columns) or lists with another size is
    placed from its symbols as before, and so is a kind (data or BSS) of a
    module that the map gives no row for.

    **More than one code hunk** (several `SECTION`s, or a link that does not
    merge its code) works: gdb is given the first hunk's symbols as the program's
    file and each of the others as a library, loaded where volamos loaded
    the hunk, so `info sharedlibrary` lists them as `/volamos/hunkN.elf` and
    breakpoints and stepping by line, `backtrace` and `list` work in all of
    them. A function with no `SRC6` information (hand-written assembler) has
    no frame table, so `backtrace` stops at it. The file-scope variables of
    every hunk's modules are in the first hunk's file, as where they are does
    not depend on the hunk of the module; the `static`s of functions in the
    later hunks are not. A program whose first hunk is not code (a data hunk
    first) has all its code hunks as libraries, with no variables.

    Not covered: the parameters of a function type (gdb sees `int (*)()`), and a variable
    that moves between registers in optimised code. A file-scope variable
    needs the program linked with `ADDSYM`, so that a symbol gives the base
    of its module's data, and a `static` is placed only if the module also
    exports a variable of the same kind (data or BSS): a `static int count;`
    in a module that exports nothing is not shown, unless the link also wrote
    a **map file** (below). Unwinding relies on SAS/C's habit of
    pushing a call's arguments and popping them again, and in a function
    that pushes for several calls and pops once at the end, a caller's
    locals can show the wrong values (`up` from inside the callee). A
    program with no `LINE` data, such as a gcc build, gets no file from
    volamos, and gdb reads the symbols from the file it is given, as above.
- **Errors.** A run that would end with a volamos error (exit code 98 --
  see [Exit codes](#exit-codes)) stops in gdb instead, as `SIGSEGV`, or
  as `SIGABRT` for an unimplemented or failed library call, with the
  registers and memory in the state of the failure, and the program
  counter at the faulting instruction: for a library call, its vector,
  with the caller's return address on top of the stack. The error
  message is printed to stderr when it happens. The program cannot be
  resumed: continuing ends the run, with the same error and exit code
  as without a debugger. A `stepi` that jumps to an unmapped address
  completes first, with the program still running, so that `set $pc`
  can recover.
- **Sanitizer violations.** With [`--sanitize`](#-sanitize) or one of
  the flags that imply it, the first violation at each instruction
  stops the program as `SIGSEGV`, and is printed to stderr with the
  instruction's address. The instruction has executed: gdb shows the
  next one, which can be on the next source line, and a write has
  already changed memory. Unlike an error, the program can be resumed:
  `continue` runs on, and the violation is in the report at exit too.
  Violations made inside a library call (a buffer too small for it) do
  not stop, and are only in the report at exit; nor do a site already
  hit before gdb attached (by startup code that ran first, or with
  `--gdbserver-nowait`), the code of a
  [`--cpu-library`](#-cpu-library-file), which the report leaves out
  too, and the violations of a program started with `System()` or
  `Execute()`, which has its own sanitizer and reports them when it
  ends.

    ```console
    $ volamos --sanitize-lowmem --gdbserver 2345 lawbreaker
    volamos: gdbserver: waiting for gdb on 127.0.0.1:2345
    Breaking the law...
    volamos: gdbserver: sanitizer: invalid 4-byte write at 0x00000000 (NULL pointer or small offset from one) from PC 0x00003b16 (at _main+0xa)
    ```

    ```console
    (gdb) continue
    Program received signal SIGSEGV, Segmentation fault.
    main () at lawbreaker.c:12
    12	    printf("...and getting away with it\n");
    (gdb) list *0x3b16,
    0x3b16 is in main (lawbreaker.c:10).
    10	    *(volatile unsigned long *)0 = 0xABADC0DE;
    (gdb) x/x 0
    0x0:	0xabadc0de
    ```

The run ends as it would have without a debugger when the program exits.
gdb is told the program's own exit code; volamos's exit code can differ,
as it does without a debugger (99 after [`--sanitize`](#-sanitize)
violations, the last command's return code under [`--shell`](#-shell)).
After `detach` the program runs to completion undebugged; `kill` ends
the run immediately, with exit code 98, and so does losing the
connection to gdb before the program has exited. A run that has already
exited or failed keeps its own result and exit code, whatever gdb does
next. Ctrl-C in volamos's own
terminal while it waits for gdb ends the wait, also with exit code 98.
Typed while the program is stopped in gdb, it is discarded: the program
gets no break signal for it when gdb resumes it. Except after a single
step: gdb runs `step` and `next` as a series of single steps, so a Ctrl-C
typed between them goes to the program. Typed twice during one
stop, it terminates volamos, as two in a row do at any time.

With [`--cpu-library`](#-cpu-library-file), the library is opened before
volamos waits for gdb, which still finds the program stopped at its
first instruction.

Limitations:

- gdb sees a single thread, with the registers of the current task, and
  all tasks stop together. In a program that starts tasks
  (`CreateNewProc()`, or `System()` with `SYS_Asynch`), a step or a
  continue across a `Wait()` or a `Permit()` can stop in another task,
  on that task's stack, and a breakpoint in code shared by several
  tasks stops in any of them.
- A program started with a synchronous `System()` or with `Execute()` is
  not debugged: it runs to completion while the debugged program is
  inside the call.
- Breakpoints are compared with the full 32-bit program counter. On a
  68000 or a 68010, which have a 24-bit address bus, a jump through a
  pointer with flag bits in its top byte does not match a breakpoint on
  the code it reaches.
- gdb has no symbols for a library loaded from disk: see
  `monitor segments` above for its addresses.
- An overlay executable's addresses are not reported to gdb or by
  `monitor segments` (its hunks are not all loaded up front): breakpoints by
  symbol name do not work there. With [`--workbench`](#-workbench) or
  [`--shell`](#-shell), gdb's first stop is in the startup code or the shell
  that loads the program, not at the program's first instruction.
- Watchpoints.

A debugged program runs on the interpreter, about as fast as with
`--no-jit`: [`--jit`](#-jit-no-jit) has no effect until gdb detaches.

Off by default, and CLI-only: it is not settable from `~/.volamos`/
`.volamos`. Cannot be combined with
[`--timeout`](#-timeout-seconds-max-instructions-n), which would count
the time the program spends stopped in the debugger; a `TIMEOUT` from a
config file is ignored instead, with a note on stderr.
`--max-instructions` still applies, and stops in gdb as `SIGXCPU`
before ending the run.

## `--gdbserver-nowait`

With [`--gdbserver`](#-gdbserver-addrport), starts the program
immediately instead of waiting for gdb. volamos listens while the
program runs, with [`--jit`](#-jit-no-jit) if enabled:

```console
$ volamos --gdbserver 2345 --gdbserver-nowait prog
volamos: gdbserver: listening on 127.0.0.1:2345
```

- **Without gdb** the program runs to completion as usual. Polling for
  a connection has the overhead of
  [`--timeout`](#-timeout-seconds-max-instructions-n): about 5% under
  `--no-jit`, negligible with the JIT.
- **gdb can attach at any time**: `target remote :2345` stops the
  program, and the session continues as with `--gdbserver` alone. A
  program blocked inside a library call stops when the call returns,
  and one inside a synchronous `System()` or `Execute()` when the child
  program has exited.
- **gdb can reattach.** After `detach`, or when the connection is lost,
  the program continues and volamos keeps listening. Only one gdb at a
  time: a second connection during a session is closed after a second.
- **Other clients are rejected** without stopping the program: a
  connection must start with a gdb packet within 2 seconds, or it is
  closed.
- **A failed run waits for gdb** instead of exiting. The error is
  printed, then `volamos: gdbserver: waiting for gdb on ADDR`, and gdb
  finds the program in the state of the failure:

    ```console
    $ m68k-amigaos-gdb crash
    (gdb) target remote :2345
    0xdeadbeee in ?? ()
    (gdb) bt
    #0  0xdeadbeee in ?? ()
    #1  0x00003714 in call_handler (n=7) at crash.c:11
    #2  0x00003726 in main () at crash.c:16
    ```

    gdb reports that stop as `SIGTRAP`, whatever the error was. The run
    ends with the error and exit code 98 when gdb detaches, kills or
    continues, or on Ctrl-C in volamos's own terminal. A lost
    connection does not end it: volamos keeps waiting.

A failed run does not exit on its own in this mode, so do not use it in
an unattended test run without an external timeout. The exception is
`--max-instructions`: reaching it ends the run with exit code 97, as
without a debugger. [`--sanitize`](#-sanitize) violations stop the
program only while gdb is attached, as with `--gdbserver` alone; one
made while no gdb is attached is only reported at exit, and a later
violation at the same site does not stop either.

Off by default, and CLI-only. Cannot be combined with `--timeout`.

## `--net[=host|loopback]`

Gives the guest `bsdsocket.library`, whose sockets are the host's TCP and
UDP sockets. Without it, opening the library fails, as on a system with no
TCP/IP stack running.

- `--net`, `--net=host`: the guest reaches the host's network, as any host
  program does.
- `--net=loopback`: the guest reaches only the host's loopback interface,
  as a TCP/IP stack with no network interface but its loopback. For tests
  that must not reach the network:
  - `bind()` to `INADDR_ANY` binds to `127.0.0.1`, and to an address off
    127.0.0.0/8 fails with `EADDRNOTAVAIL`; `listen()` and `sendto()` on a
    socket with no address bind it to `127.0.0.1` too;
  - `connect()` and `sendto()` to an address off 127.0.0.0/8 fail with
    `ENETUNREACH`;
  - names resolve with no name server: `gethostbyname()` answers a numeric
    address and the host table's `localhost` and `loopback`, and fails with
    `TRY_AGAIN` for any other name; `gethostbyaddr()` answers only
    `127.0.0.1`;
  - `getaddrinfo()` does the same, failing with `EAI_AGAIN`, and finds no
    IPv4 address for `AI_ADDRCONFIG`; `getnameinfo()` names only
    `127.0.0.1`, and answers other addresses numerically, or with
    `NI_NAMEREQD` fails with `EAI_AGAIN`;
  - `gethostname()` answers `localhost`, and `gethostid()` 0.

The value goes after `=`: in `--net loopback`, `loopback` is the program.
Off by default, and CLI-only: a config file can't turn it on.

## `--workbench`

Starts `<program>` the way Workbench starts a tool, instead of the way a
shell starts a command. Default: off (a shell start).

```sh
volamos -V SYS:./assets --workbench ./assets/mytool ./assets/notes.txt
```

A Workbench-started process has no CLI (`pr_CLI` is 0), `A0`/`D0` are 0,
and a `WBStartup` message is already waiting on its process port
(`pr_MsgPort`). The C runtimes' startup code (libnix, newlib, clib2)
takes that path when `pr_CLI` is 0: it waits for the message, calls
`main()` with `argc` 0 and the message as `argv`, makes the tool's
directory the current directory, and opens a console for stdio
(`CON://///AUTO/CLOSE/WAIT` by default). Test that path here, not just
the shell one.

The words after `<program>` are **project files**, not a command line.
They become further entries of the message's `sm_ArgList` (entry 0 is
the program itself), as when you double-click a project icon with the
tool as its default tool. Each entry's `wa_Lock` is a lock on the
file's directory and `wa_Name` the file's name. A directory that no
[`-V`](#-v-volume-namehostdir) volume covers gets a volume of its own,
named after it (see
[A program's own directory](Volumes-and-Assigns.md#a-programs-own-directory)),
so `--workbench hello hello.c` works as typed. `sm_ToolWindow` is `NULL`.

- The return code is the program's, as for a shell start. Workbench
  waits for the program to reply to the message, which its startup code
  does as it exits. If the program exits without replying, volamos says
  so on stderr.
- `CON:` and `RAW:`, with or without a window specification, open the
  host's console, as `*` already did. There are no windows to size.
- The program is loaded as a seglist (as Workbench does, and as the
  message's `sm_Segment` needs), like every program.
- A tool reads its tool types the usual way: `GetDiskObject` on the
  name in `wa_Name` (with `CurrentDir` on `wa_Lock`) loads `<name>.info`
  from the host, and `FindToolType` works on the result. Put the
  program's `.info` file beside it. See
  [`icon.library`](Supported-Libraries.md#iconlibrary) for what is read
  and written, and [Examples](Examples.md#testing-a-tool-the-way-workbench-starts-it).
- Not a config-file key: it changes what the arguments after `<program>`
  mean.

## `--shell`

Runs `<program>` as an AmigaDOS **Shell**, interactively, instead of as a
command that runs once and exits. Default: off. Experimental.

```sh
python3 tools/extract_rom_shell.py kick314.rom Shell-Seg   # once
volamos --shell --cpu 68020 -V SYS:./wb314 Shell-Seg
```

You get the real Shell's prompt (`0> `) and can type commands: its
built-ins (`Echo`, `CD`, `Stack`, `Prompt`, `If`/`Skip`/`Lab`, `Ask`,
`Failat`, `Why`, `Fault`, ...), commands from `C:` (found on the volumes
you gave with `-V`/`-a`), `Execute` scripts, and `>` redirection. A
program waiting at the prompt reads the terminal as it would on an
Amiga: `Ctrl+D` at the prompt ends the Shell (`Process 0 ending`), and
`Ctrl+C` interrupts a running command.

**Where the Shell comes from.** volamos ships none. In Kickstart 3.x the
Shell is not a disk file: it is the resident module `shell`, part of the
ROM. `tools/extract_rom_shell.py` cuts it out of a ROM image of your own
and rebuilds the hunk executable it was linked from (the module is the
same `Shell-Seg` layout that later releases put in `L:`, with its
addresses already resolved for the ROM, which the script turns back into
relocations). The 3.1.4 ROM's Shell (`shell 46.10`) is the one this has
been run with. A `Shell-Seg` from Workbench 3.2 does not run: it needs
`dos.library` 47 and private functions of it. The tool also extracts
the Kickstart 3.1 ROM's Shell (`shell 40.2`), but that one does not work
yet: it starts, but its built-in commands are not found and it fails
while running an external one, so it relies on more of `dos.library`'s
internals than 46.10 does. A ROM from an Amiga Forever / Cloanto package
is encoded: decode it first (`amirom normalize -k rom.key in.rom out.rom`
from [amiga-tools](https://github.com/sidick/amiga-tools)).

- The return code is what the Shell replies its startup packet with: the
  last command's return code, so `0` after a session whose last command
  worked and `10` or `20` after one that failed.
- `<program>` is the extracted Shell, loaded as a seglist, so `--sanitize`
  reports for it carry addresses but no source locations. `[args...]` are
  not used.
- Output is flushed after every write when stdout is a terminal, so the
  prompt appears before you type (it has no newline to flush it).
- Not supported yet: aliases (`Alias` fails with `Can't set`),
  background commands (`Run`) and pipes, which need a second Shell
  process, and more than one Shell (`NewShell`/`NewCLI`).

## `--config FILE`, `--no-config`

By default volamos reads `./.volamos`, the `.volamos` next to
`<program>` and `~/.volamos` (see [Configuration Files](Configuration.md)).

- `--config FILE` reads `FILE` instead of all three. Unlike those, it
  must exist: a missing `FILE` is an error (exit code 98). Relative
  host paths in it resolve against its own directory, like any config
  file's.
- `--no-config` reads no config file at all, so only the command line
  and the built-in defaults apply.

Flags on the command line still win over `FILE`, and the two can't be
given together. Use either when a run mustn't depend on whose home
directory or working directory it happens in: a test, a CI job, or a
bug report that has to reproduce on someone else's machine.

```sh
volamos --no-config --cpu 68020 crash-repro args
volamos --config ci/volamos.conf toolchain/PhxAss src/main.s
```

## `--completions SHELL`, `--man-page`

`--completions SHELL` prints a completion script for `bash`, `elvish`,
`fish`, `powershell` or `zsh`, and `--man-page` prints the `volamos(1)`
man page in roff. Both write to standard output, exit, and take no
`<program>`. See [Installation](Installation.md#shell-completions-and-man-page)
for where to put them.

In bash, zsh and fish, completion offers volamos's flags only before
`<program>`. After it, every word is the guest's, so those shells
complete file names. The elvish and PowerShell scripts still offer
volamos's flags there.

## No flags at all

With the [built-in defaults](Volumes-and-Assigns.md#standard-defaults)
active (the default), `SYS:`, `C:`, `S:`, `LIBS:`, `DEVS:`, `ENVARC:`,
`RAM:`, `T:`, and `ENV:` all resolve out of the box even with no `-V`/
`-a`/`--cwd`/`--auto-assign` given — backed by empty host directories
created only on first actual use, so [Getting Started](Getting-Started.md)'s
first two examples (which never touch the filesystem at all) leave no
trace on disk either way. Any other name still fails cleanly with an
`IoErr()` — a typo isn't silently treated as a new empty volume.

With `--no-defaults`, or if none of the above apply, no volume/assign
filesystem is installed at all: `dos.library` path-based calls
(`Open`, `Lock`, `Examine`, ...) fail cleanly with an `IoErr()`, but
`Input`/`Output`/`PutStr`/`IoErr`/`SetIoErr` (and anything that doesn't
touch a path) still work.
