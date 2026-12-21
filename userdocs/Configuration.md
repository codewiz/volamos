# Configuration Files

Typing out the same `-V`/`-a`/`--cwd`/`--stack`/etc. flags on every
invocation for a given project gets old fast. `~/.volamos` supplies
default values for volamos's own flags; a `.volamos` file next to the
binary being launched (in `<program>`'s own containing directory)
overrides it, so a toolchain installation can carry its own settings;
a `.volamos` file in the current directory overrides both for
per-project settings; an explicit flag on the command line always
wins over all three. `--config FILE` and `--no-config` replace the lookup, for runs that
must not depend on any of these files (see
[below](#choosing-which-files-are-read)). No config file can choose
*what to run* —
`<program>`/`[args...]` are never config-file settable, only the
scaffolding flags around them.

## Grammar

`KEY=VALUE` per line. Blank lines and lines starting with `#` are
ignored; whitespace around the `=` is trimmed:

```
# ~/.volamos -- example global defaults
VOLUME=SYS:/home/me/amiga
VOLUME=WORK:/home/me/work
ASSIGN=LIBS:SYS:libs+SYS:libs2
CWD=SYS:
AUTO_ASSIGN=/home/me/amiga-volumes
STACK=256K
RAM=32M
CPU=68020
FPU=true
JIT=false
VERBOSE=false
SNOOP=false
```

Each key mirrors a [CLI Reference](CLI-Reference.md) flag directly:

| Key | Equivalent flag | Notes |
|---|---|---|
| `VOLUME` | `-V`/`--volume` | `NAME:hostdir`, repeatable |
| `DISK` | `-D`/`--disk` | `IMAGE[,rw][,unit=N][,removable][,mount=NAME][,part=NAME][,mountall]`, repeatable; a relative `IMAGE` is taken from the config file's directory |
| `ASSIGN` | `-a`/`--assign` | `NAME:target[+target...]`, repeatable |
| `READ_ONLY` | `--read-only` | a volume or assign `NAME`, repeatable; see [Read-only volumes](Volumes-and-Assigns.md#read-only-volumes-read-only) |
| `NO_SIDECARS` | `--no-sidecars` | a volume or assign `NAME`, or `*` for all, repeatable; see [Metadata sidecars](Volumes-and-Assigns.md#metadata-sidecars-no-sidecars) |
| `PATH` | `--path` | an Amiga directory for the command search path, repeatable; see [`--path`](CLI-Reference.md#-path-dir) |
| `VAR` | `--var` | `NAME=VALUE` (so `VAR=NAME=VALUE`), repeatable |
| `CWD` | `--cwd` | |
| `AUTO_ASSIGN` | `--auto-assign` | |
| `STACK` | `--stack` | same `K`/`M`-suffixed `SIZE` syntax |
| `RAM` | `--ram` | same `K`/`M`-suffixed `SIZE` syntax; cannot be combined with the region keys |
| `CHIP`, `FAST`, `SLOW`, `ACCEL`, `Z3` | `--chip`, `--fast`, `--slow`, `--accel`, `--z3` | resize one class of RAM; see [the memory map](CLI-Reference.md#guest-memory-map). `RAM` and these are two spellings of one setting: a higher-precedence source using one spelling (e.g. `--fast 4M` on the command line) replaces the other spelling from a lower one (`RAM=16M` in a config file) instead of conflicting; setting both in the *same* source is an error |
| `CPU` | `--cpu` | same model names |
| `FPU` | `--fpu`/`--no-fpu` | `true`/`false` |
| `JIT` | `--jit`/`--no-jit` | `true`/`false` |
| `TIMEOUT` | `--timeout` | seconds, fractions allowed; ignored, with a note on stderr, in a run with [`--gdbserver`](CLI-Reference.md#-gdbserver-addrport) |
| `MAX_INSTRUCTIONS` | `--max-instructions` | a count, with an optional `K`/`M`/`G` suffix |
| `DATE` | `--date` | Unix seconds or an ISO date-time (UTC); see [`--date`](CLI-Reference.md#-date-when-date-advance-source_date_epoch) |
| `DATE_ADVANCE` | `--date-advance` | `true`/`false` |
| `VERBOSE` | `-v`/`--verbose` | `true`/`false` |
| `SNOOP` | `-s`/`--snoop` | `true`/`false` |
| `TERM_ESCAPES` | `--term-escapes` | `auto`/`on`/`off` |
| `TERM_CHARSET` | `--term-charset` | `auto`/`on`/`off` |
| `KEY` | `--key` | `HOSTKEY=AMIGAKEY` (so `KEY=F12=HELP`), repeatable; see [Keyboard and Terminal Input](Keyboard.md) |
| `DEFAULTS` | `--defaults`/`--no-defaults` | `true`/`false`; see [Volumes and Assigns](Volumes-and-Assigns.md#standard-defaults) |
| `VOLUMES_DIR` | `--volumes-dir` | where the default `SYS:` volume lives |

`VOLUME`/`ASSIGN`/`READ_ONLY`/`NO_SIDECARS`/`VAR`/`KEY` are **repeatable** — one line per
entry, same as giving `-V`/`-a`/`--read-only`/`--var`/`--key` more than
once. Every source's `READ_ONLY` names apply together: a config file can
make a volume read-only, and nothing else can make it writable again. Every other key is **singular**: if
the same key appears more than once in one file, the last line wins
(the same rule repeating a CLI flag already follows).

Relative `VOLUME`/`AUTO_ASSIGN` host directories in a config file
resolve against **the config file's own directory**, not against
wherever volamos happens to be invoked from. A self-contained
toolchain's `.volamos` can therefore say `VOLUME=LIB:lib` and mean
"the `lib` subdirectory next to me" for every caller. (A relative path
given on the command line still resolves against the process working
directory, like any CLI path. For a `./.volamos` the two rules give
the same answer; for `~/.volamos` this rule means relative paths
resolve against your home directory.)

## The program-directory `.volamos`

A `.volamos` in the launched binary's own containing directory is
consulted between the current-directory file and `~/.volamos`. This
makes a toolchain installation fully self-contained and invocable from
anywhere — for example, with SAS/C installed under `~/amiga/sasc` and
this next to its binaries:

```
# ~/amiga/sasc/c/.volamos
VOLUME=SC:..
VOLUME=LIB:../lib
VOLUME=INCLUDE:../include
CPU=68020
```

`volamos ~/amiga/sasc/c/sc hello.c` picks these up regardless of your
shell's own current directory (the relative paths resolve against
`~/amiga/sasc/c`, the file's directory), and `hello.c` is found where you
are: the guest starts in your shell's current directory, not in the toolchain's
first volume (see [`--cwd`](CLI-Reference.md#-cwd-amigapath)). A bare program name with no
directory part (`volamos sc`) has no separate program-directory file —
its directory *is* the current directory, which the higher-precedence
`./.volamos` already covers. If two sources name the same physical
file (e.g. you `cd` into the toolchain directory itself), it's loaded
once, at the higher precedence.

## Precedence

For `CWD`/`AUTO_ASSIGN`/`STACK`/`RAM`/`CPU`/`FPU`/`JIT`/`VERBOSE`/`SNOOP`:

```
command-line flag  >  ./.volamos  >  <program-dir>/.volamos  >  ~/.volamos  >  built-in default
```

The program-directory file sits *below* `./.volamos` so a
project-local override still beats a toolchain's own defaults, and
*above* `~/.volamos` so a blanket home-directory preference can't
silently override what a toolchain declares it needs.

For `VOLUME`/`ASSIGN`: entries from every source all apply — nothing
is silently dropped — but where the **same `NAME:`** appears in more
than one source, the higher-precedence source's mapping for that name
wins, in the same order as above. A worked example:

```
# ~/.volamos
VOLUME=SYS:/home/me/amiga
VOLUME=LIBS:/home/me/amiga/libs
```

```
# ./.volamos, in a project directory
VOLUME=SYS:/home/me/project-a/amiga
```

Running `volamos fixtures/hello` from that project directory resolves
`SYS:` to `/home/me/project-a/amiga` (the local file's mapping for the
same name wins) while `LIBS:` still resolves to
`/home/me/amiga/libs` (only the global file mentions it, so it applies
unchanged). Adding `-V SYS:/tmp/override` on the command line would
win over both, same as any other flag.

`PATH` entries from every source all apply too, the highest-precedence
source's directories first (the command line, then `./.volamos`, and so on
down), so a project can put its own tools ahead of a global setting.

`VAR` works the same way: every source's variables are set, and where
the same name appears in more than one source, the higher-precedence
value wins (`--var` over `./.volamos`, and so on down). Within one
source the last line for a name wins. Leading and trailing whitespace
around a config-file value is trimmed, so a value that needs it has to
be given with `--var`.

## Choosing which files are read

`--config FILE` reads `FILE` as the only config file, in place of
`./.volamos`, the program-directory file and `~/.volamos`. It follows
the same grammar, and its relative host paths resolve against its own
directory. Unlike the usual three, it must exist. `--no-config` reads
none at all. Either way, flags on the command line still win.

```sh
# A CI job that ignores whatever ~/.volamos the runner has:
volamos --config ci/volamos.conf toolchain/PhxAss src/main.s

# A bug report: no config file, every setting on the command line.
volamos --no-config --cpu 68020 --stack 64K crash-repro args
```

## Errors

A missing config file is not an error — most invocations won't have
one at either location. A config file that exists but can't be read,
or contains a malformed line, fails with a clear diagnostic naming the
file, the line number, and the problem:

```console
$ cat ~/.volamos
STACK=notanumber
$ volamos fixtures/hello
volamos: /home/me/.volamos: line 1: --stack expects a byte count (optionally K/M-suffixed), got "notanumber"
```

## Next steps

- [CLI Reference](CLI-Reference.md) for the exact flags these keys
  mirror.
- [Volumes and Assigns](Volumes-and-Assigns.md) for the full `-V`/`-a`
  path-resolution model `VOLUME`/`ASSIGN` entries feed into.
