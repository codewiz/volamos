# Examples

Task-oriented recipes beyond [Getting Started](Getting-Started.md)'s
tour — nested program execution, directory listing, scripting volamos
in a shell/CI pipeline, and diagnosing an unfamiliar binary. All
commands below use volamos's own test fixtures (`fixtures/`) and are
run from the repository root; see [CLI Reference](CLI-Reference.md) for
every flag and [Volumes and Assigns](Volumes-and-Assigns.md) for the
full `-V`/`-a` path model.

## Running a program that shells out to another program

Real AmigaOS programs routinely run other programs via `System()`/
`Execute()` (build tools invoking a compiler, a script invoking a
utility) or `RunCommand()` (running an already-`LoadSeg`'d segment
list directly). volamos runs the nested program to completion — same
volumes/assigns, same `--stack`/`--ram`/`--cpu`/`--fpu` — before
returning control to the parent, with the nested program's own stdout
interleaving correctly with the parent's:

```console
$ volamos -V TEST:fixtures fixtures/systest
sys arg
after system
$ echo "exit=$?"
exit=42
```

`fixtures/systest` calls `SystemTagList()` (the `System()` C-level
call's underlying LVO) to run `TEST:echoargs sys arg` — resolving
`TEST:echoargs` requires the volume mapping above, since the nested
program is loaded exactly like any other guest executable, by path.
It checks the nested run's own exit code, then prints its own message
and exits `42` itself.

`RunCommand()` is the lower-level `LoadSeg` + run + `UnLoadSeg`
pattern underneath `System()`/`Execute()`/the Shell — same idea, same
requirement that whatever it names actually resolves through your
volume/assign mapping:

```console
$ volamos -V TEST:fixtures fixtures/runcmdtest
run cmd
after runcommand
$ echo "exit=$?"
exit=43
```

## Listing a directory

`Lock`/`Examine`/`ExNext` (what `Dir`/`List`-style commands use under
the hood) walk a real host directory through the volume mapping:

```console
$ mkdir -p /tmp/mydir/dir
$ touch /tmp/mydir/dir/one.txt /tmp/mydir/dir/two.txt
$ volamos -V TEST:/tmp/mydir fixtures/dirtest
one.txt
two.txt
```

## Scripting volamos in a shell pipeline or CI

volamos propagates the guest program's own exit code unchanged (see
[CLI Reference](CLI-Reference.md#exit-codes)), so a script can check it
exactly as it would for a native command:

```sh
#!/bin/sh
set -e
if volamos -V TEST:fixtures fixtures/systest; then
    echo "guest program exited 0"
else
    echo "guest program failed: exit $?" >&2
    exit 1
fi
```

For a headless CI job running an original Amiga toolchain (an
assembler, a linker, a build script) against real input files on the
runner's filesystem, `-V`/`-a` map the job's working directories the
same way, and `--auto-assign` covers any volume name the toolchain
references but the job doesn't need to care about individually:

```sh
volamos -V SRC:$PWD/src -V OBJ:$PWD/build --auto-assign /opt/amiga-vols toolchain/PhxAss
```

There's no display, windowing system, or Amiga hardware dependency —
see the [README](https://github.com/sidick/volamos#platform-support)'s
"Platform support" section.

## Running hunk binaries directly on Linux

Linux's `binfmt_misc` hands any executed file whose first bytes match a
registered magic number to an interpreter. Every loadable AmigaOS
executable starts with `HUNK_HEADER`, the big-endian longword
`$000003F3`, so registering volamos for that magic lets you run a 68k
tool as `./PhxAss args` — handy for a cross-build Makefile or a test
script that calls an Amiga assembler, linker or freshly built test
binary as if it were native. Object files start with `HUNK_UNIT`
(`$000003E7`) instead, so they aren't matched. Disk libraries, devices
and handlers are hunk executables too, so the kernel hands one of those
to volamos as well if it is marked executable and run; volamos then runs
it as a CLI program, which usually just returns at once rather than
failing with `exec format error`.

Register it for the current boot (as root):

```sh
printf '%s' ':volamos:M::\x00\x00\x03\xf3::/usr/local/bin/volamos:F' \
    > /proc/sys/fs/binfmt_misc/register
```

The `\x` escapes must reach the kernel as text, which is why this uses
`printf '%s'`: some shells' `echo` (zsh's, or `echo -e`) turns them into
raw bytes, and the registration then fails with `Invalid argument`.

To keep the registration across reboots, create
`/etc/binfmt.d/volamos.conf` holding just this line, with no quotes;
`systemd-binfmt` loads it at boot:

```text
:volamos:M::\x00\x00\x03\xf3::/usr/local/bin/volamos:F
```

To remove the registration, `echo -1 > /proc/sys/fs/binfmt_misc/volamos`.

Then mark the binary executable on the host and run it:

```console
$ chmod +x echoargs
$ ./echoargs -v -- "two words"
-v -- "two words"
```

Things to know:

- **Everything on the command line goes to the guest.** The kernel runs
  `volamos <path-to-binary> <args...>`, so `-v` above is an argument
  for the guest, not volamos's `--verbose`. volamos's own settings have
  to come from config files; the
  [program-directory `.volamos`](Configuration.md#the-program-directory-volamos)
  suits this well, since a toolchain directory can carry its own
  `VOLUME`, `CPU` and `STACK` settings and work from anywhere. A
  `./.volamos` in the directory you run it from still takes
  [precedence](Configuration.md#precedence) over it, key by key. Flags
  with no config key, such as `--workbench` or `--gdbserver`, need
  volamos to be run explicitly.
- **The `F` flag** makes the kernel open the interpreter once, when the
  line is registered, rather than looking up `/usr/local/bin/volamos`
  each time a binary runs. With it, a binary runs inside a chroot or
  a container that doesn't contain volamos at all. Without it, such a
  run fails with a confusing `not found` for the binary itself, because
  the interpreter path is missing. This needs a statically linked
  volamos, such as a [release binary](Installation.md#prebuilt-release-binary)
  or the one in the [container image](Installation.md#container-image):
  a dynamically linked build (one you built from source against glibc,
  say) still needs its own loader and libraries, which the kernel looks
  up inside the chroot or container, so it fails there with the same
  `not found`.
- **Containers share the host kernel's registration.** Registered on
  the Docker host with `F`, a hunk binary runs in any container,
  privileged or not, without volamos in the image. On Docker Desktop
  the "host" is Docker's Linux VM: register it from a privileged
  container that has the static Linux `volamos` binary bind-mounted at
  the interpreter path. It has to be the Linux build for the VM's
  architecture, not the macOS one: `aarch64-unknown-linux-musl` on
  Apple Silicon, `x86_64-unknown-linux-musl` on an Intel Mac (from the
  [release archives](Installation.md#prebuilt-release-binary), or
  copied out of the [container image](Installation.md#container-image)).
  A binary for the wrong architecture still registers, but every hunk
  binary then fails with `exec format error`. The registration lasts
  until the VM restarts:

    ```sh
    docker run --rm --privileged \
        -v "$PWD/volamos:/usr/local/bin/volamos:ro" debian:stable-slim sh -c '
      mount -t binfmt_misc binfmt_misc /proc/sys/fs/binfmt_misc
      printf "%s" ":volamos:M::\x00\x00\x03\xf3::/usr/local/bin/volamos:F" \
          > /proc/sys/fs/binfmt_misc/register'
    ```

macOS has no equivalent of `binfmt_misc`. A small wrapper script per
tool, on your `PATH`, does the same job:

```sh
#!/bin/sh
# ~/bin/PhxAss
exec volamos "$HOME/amiga/phxass/PhxAss" "$@"
```

## Diagnosing an unfamiliar binary

Before mapping any volumes, run with `-s`/`--snoop` to see exactly
which libraries and files a binary you don't know actually touches:

```console
$ volamos -s fixtures/exectest
snoop: library "dos.library" -> base 0x00000800 (real)
snoop: library "utility.library" -> base 0x00000c00 (real)
exec ok
```

That tells you which libraries are in play before you need
[Supported Libraries](Supported-Libraries.md) to check whether a
specific call is implemented, or `-v`/`--verbose` for the full
per-call trace (library, LVO, handler) if something still isn't
behaving as expected.

## Hunting a memory bug

When a program misbehaves in ways that smell like memory corruption —
output that changes run to run, a crash that moves when you add a
`printf` — `--sanitize` checks every guest memory access against a
shadow map:

```console
$ volamos --sanitize fixtures/memtest overrun
overrun: writing 1 byte past a 32-byte block
sanitizer: 1 distinct violation(s):
  invalid 1-byte write at 0x00002ee0 (heap redzone) from PC 0x00002af6
```

The `fixtures/memtest` and `fixtures/stacktest` fixtures each take a
mode argument and misbehave deliberately, so they're a quick way to see
what each detector's output looks like: `overrun`, `underrun` and `uaf`
for heap bugs, `below` and `smash` for stack ones. Their `clean` modes
report nothing, which is the property that makes the flag worth
trusting on your own programs.

A violation report gives you the faulting PC, so pair it with a
disassembly (or `-v`/`--verbose` to see which library call was in
flight) to find the code responsible. Note that `--sanitize` forces the
interpreter, so a sanitized run is slower — it's a debugging mode, not
something to leave on.

See [CLI Reference](CLI-Reference.md#-sanitize) for what each detector
catches and the one class it can't see.

## Debugging a program with gdb

When a report is not enough and you want to stop the program and look,
`--gdbserver` runs it under gdb. Build with `-g`, start volamos in one
terminal, and it waits before the program's first instruction:

```console
$ m68k-amigaos-gcc -g -mcrt=nix20 hello.c -o hello
$ volamos --gdbserver 2345 hello
volamos: gdbserver: waiting for gdb on 127.0.0.1:2345
```

In another, give `m68k-amigaos-gdb` the same file for its symbols and
connect:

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
(gdb) finish
0x00003746 in main () at hello.c:20
20	        total += triple(i);
Value returned is $1 = 3
(gdb) next
21	        printf("i=%d total=%d\n", i, total);
(gdb) next
19	    for (int i = 1; i <= 3; i++) {
(gdb) print total
$2 = 3
```

The second `next` stepped over `printf` and everything under it,
`dos.library`'s `Write()` included, and the line it printed is in
volamos's terminal.

A program that crashes stops in gdb where volamos would have given up,
with its registers and stack still there. This one jumped through a bad
function pointer, and the backtrace says from where:

```console
(gdb) continue
Program received signal SIGSEGV, Segmentation fault.
0xdeadbeee in ?? ()
(gdb) bt
#0  0xdeadbeee in ?? ()
#1  0x00003714 in call_handler (n=7) at crash.c:11
#2  0x00003726 in main () at crash.c:16
```

Breakpoints are not written into the program, so they also work in a
library loaded from disk and in code that runs under `Forbid()`;
`monitor segments` says where a library's code is. See
[CLI Reference](CLI-Reference.md#-gdbserver-addrport) for the rest.

## Giving a program more room to run

Some programs (deep recursion, large buffers, a bigger toolchain
pass) need more stack or address space than the defaults (64 KiB
stack, and a CPU-dependent amount of RAM: 11.5 MiB on a 68000, 74 MiB on
a 68020 and later). Both are configurable, and volamos fails cleanly
rather than crashing if `--stack` doesn't actually fit inside the RAM:

```sh
volamos --stack 1M --ram 8M fixtures/hello

# Or size the classes of RAM individually (see the memory map):
volamos --cpu 68030 --fast 4M --accel 128M fixtures/hello

# Past 16 MiB of RAM, ask for a 32-bit CPU too -- a 68000 cannot address
# more than that, so volamos refuses the pairing rather than misbehaving.
volamos --stack 1M --ram 64M --cpu 68020 fixtures/hello
```

See [CLI Reference](CLI-Reference.md#-stack-size) and
[CLI Reference](CLI-Reference.md#-ram-size) for the exact defaults,
syntax, and error behavior.

## Testing a tool the way Workbench starts it

A tool that reads its settings from its icon takes a different path
from a shell start: there is no command line, only a `WBStartup` message,
and the settings are the icon's tool types. Put the tool's `.info` file
(copied from an Amiga, or written by the program itself with
`PutDiskObject`) beside it and start it with
[`--workbench`](CLI-Reference.md#-workbench):

```sh
ls assets
#   mytool  mytool.info  notes.txt
volamos -V SYS:./assets --workbench ./assets/mytool ./assets/notes.txt
```

The program finds its own tool types with `GetDiskObject` and
`FindToolType`, exactly as it would under Workbench, and the project
file arrives as the second `sm_ArgList` entry. A tool that is missing
its `.info` gets `NULL` and `IoErr()` back, as on a real machine, so the
"no icon" branch can be tested the same way by removing the file.

## Running a real AmigaDOS Shell

The Shell of a 3.1.4 Kickstart ROM runs interactively, with your volumes
as its disks. You need a ROM image of your own: volamos ships none.

```sh
python3 tools/extract_rom_shell.py kick314.rom Shell-Seg
volamos --shell --cpu 68020 -V SYS:./wb314 Shell-Seg
```

```text
0> prompt "vol> "
vol> version
Kickstart 40.10, Workbench 40.10
vol> dir SYS:S
Shell-Startup     Startup-Sequence
vol> echo done >RAM:log
vol> type RAM:log
done
```

`Ctrl+D` at the prompt ends it. See [`--shell`](CLI-Reference.md#-shell).

## Next steps

- [CLI Reference](CLI-Reference.md) for every flag in full detail.
- [Volumes and Assigns](Volumes-and-Assigns.md) for multi-assign
  search order and the exact Amiga path-resolution rules.
- [Supported Libraries](Supported-Libraries.md) for what's implemented
  today, if you're pointing volamos at your own real Amiga binary.
