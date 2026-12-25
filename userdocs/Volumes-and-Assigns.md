# Volumes and Assigns

AmigaOS paths (`SYS:work/foo`) don't mean anything to a host OS. `-V`
and `-a` (see [CLI Reference](CLI-Reference.md)) build a mapping from
Amiga volume/assign names onto real host directories — the same way
mounting a device or running `ASSIGN` does on a real Amiga — so a guest
program's `Open`/`Lock`/`Examine`/etc. calls resolve to real files on
your machine.

volamos also installs a small set of [standard-name
defaults](#standard-defaults) — `SYS:`, `RAM:`, and the usual assigns
onto them — automatically, so the common Amiga names resolve to real
(initially empty) host directories even without any of the above. Only
`--no-defaults` (or if that layer genuinely has nothing to offer, e.g.
a name outside that standard set) falls back to installing no
filesystem at all: path-based calls fail cleanly with an `IoErr()`,
while everything else (`Input`/`Output`/`PutStr`/...) still works.

## Disk-image volumes

`-D IMAGE,mount=NAME` makes the filesystem of a disk image a volume, `NAME:`,
beside the host-directory ones (see [`-D`](CLI-Reference.md#-d-disk-imagerwunitnremovablemountnamepartname)).
It is the image's own OFS or FFS (all of `DOS\0` to `DOS\7`, long names
included) that the guest sees, read from and written to the blocks of the file,
so a floppy or a hard-disk image you have on hand can be listed, read and (with
`,rw`) written to as it would be on an Amiga.

- Names work as they do for any volume: `NAME:dir/file`, and relative names
  after `CurrentDir()` onto a lock there. The volume name is matched without
  regard to case. A leading `/` is the parent, as it is everywhere.
- `NAME` has to be free: mounting under the name of a host volume or an
  assign (`SYS`, `C`, anything given with `-V` or `-a`) is an error before the
  guest runs.
- A read-only volume behaves as a write-protected disk does: a file that
  exists opens in any mode but `MODE_NEWFILE`, and it is the `Write` that
  fails, with error 214.
- A directory is listed in the order its hash table holds it, which is what a
  real filesystem does, not alphabetically as a host directory is.
- An object a lock or an open file holds can't be deleted or renamed (error
  202); a file with its delete or write protection bit set is refused (222, 223).
  Shared and exclusive locks aren't told apart.
- A program can be run from the volume: `LoadSeg`, `System()` and `Execute()`
  (`NAME:C/Dir`, or a bare name while the current directory is on it, and a
  bare name that isn't there goes on to `C:` as usual) read it off the image.
  The command starts in its caller's directory, and `PROGDIR:` is the
  directory it was run from. An overlay executable works there too: its
  manager reads the nodes it needs through a file handle on the image.
- An assign can point onto a volume, with `-a C:DH0:C` or a guest's `Assign`:
  `C:foo` is then `DH0:C/foo` for every call that reaches the volume, and a
  bare command name is looked for in `C:` there, so a mounted Workbench disk
  can supply the commands. An assign onto an assign onto a volume works, and
  `NameFromLock` reports the volume's own path (`DH0:C/foo`). The target has to
  name the volume (`DH0:C`, not a path relative to the current directory), and
  only an assign with a single target is followed for a path. A
  multi-assign (`Assign C: DH0:C SYS:C ADD`) is searched on the host
  directories only by `Lock`, `Open` and the like, but a bare command name
  given to `System()` or `Execute()` is looked for in each of the `C:`
  directories in turn, on the image or the host, and the first one holding it
  is run.
- A partition of the same disk is also open through `scsi.device` as a whole;
  writing blocks that way while it is mounted isn't coordinated with the volume,
  so don't both mount a disk `,rw` and write to it raw.
- `Rename` from one volume to another is error 215, as it is for any two.
- Wildcards work: `MatchFirst`/`MatchNext` (so `List`, `Dir` and `Delete ALL`
  scan a mounted volume, `APF_DODIR` descent included) and `ExAll` list it, and
  `ExamineFH`, `ParentOfFH` and `DupLockFromFH` follow a file opened there.
  Names on a disk are Latin-1, and the guest is given them byte for byte, and
  finds a file by the same bytes (see [Names with accents](#names-with-accents)).
- A call that isn't routed there fails when it is given a name on the
  volume, a relative name while the current directory is on it, or a lock on
  it; for a name the error is 209 (`ERROR_ACTION_NOT_KNOWN`). It never falls
  back to a host directory.
- A disk given as `,removable` can't be mounted: the volume wouldn't follow
  an eject or a change of disk.
- A `System()`/`Execute()` child shares the mounted volume and starts in its
  parent's directory on it, but handles it leaves open stay open for the rest
  of the run (and so keep the object from being deleted or renamed).
- Several partitions of one disk can be mounted at once, with `,mountall` or
  one `-D` per partition (`,mount=WORK,part=DH1`). Each is a volume on the
  `DosList`, so `Info` and `LockDosList` list it, and `Info` reports its own
  size and name.
- `Inhibit`, `Format` and `Relabel` act on the whole volume (`Inhibit("DH0:",
  DOSTRUE)`, and `FALSE` to let it back, which remounts it). While inhibited
  the volume is not a DOS disk (error 225); `Format("DH0:", "Name", dostype)`
  needs it inhibited (error 202 if not) and a writable image (214), writes an
  empty `DOS\0` to `DOS\7` filesystem with a quick format, and gives it the
  volume name; `Relabel` renames it. The device name (`DH0:`) is the name the
  volume is mounted under and the label is the name the disk carries; the guest
  can use either, as on an Amiga, so after `Relabel("DH0:", "Work")` the volume
  is `DH0:` and `Work:`. (A host volume or an assign of the same name comes
  first, and a path the guest is given back, like `NameFromLock`'s, uses the
  device name. Two disks with the same label are reached by the first one
  mounted; use the mount names to tell them apart.) A label is 1 to 30 bytes
  with no `:` or `/` (error 210 otherwise). Locks taken before a
  `Format` are on the old filesystem and fail afterwards. On a host volume these
  calls fail with error 209, and on a name nothing answers to with 218.
- Links work. A hard link is the object it names, so `Lock`, `Open` and the
  rest see the target, and a listing shows it as a link under its own name. A
  soft link is followed from its own directory, from the volume root
  (`:path`), or if it spells out the volume's own name or label
  (`DH0:Tools/x`, whichever case); one that names another volume or an assign
  is "object not found" (an assign onto the volume counts as another name, so
  `TOOLS:x` in a link on `DH0:` isn't followed), and a chain of more than 16 soft links is error 217.
  `MakeLink` creates both kinds on a writable image (a hard link needs both
  ends on the one volume, error 212 otherwise), `ReadLink` gives the stored
  path, and `DeleteFile` and `Rename` act on the link itself.
- Not here yet: notification (`StartNotify`).

## Names with accents

An Amiga disk's file names are Latin-1: `caf` followed by the byte `0xE9` is
`café`. A name the guest passes in is read as UTF-8 when it is valid UTF-8,
which is what a UTF-8 aware or cross-compiled program sends and is how names
have always come through; any other byte string is read as Latin-1, so the
`0xE9` above is `é` and not an unknown character. On a host volume that is the
host file `café` (the host's names are UTF-8). On a
[disk-image volume](#disk-image-volumes) the name goes to the disk as Latin-1,
so a file found by listing can be opened, locked or matched by the same bytes,
and a pattern like `\xE9#?` matches it. A name the host layer shows the guest
(a directory listing of a host volume) is still given as UTF-8, as it was.
A host file whose name is not valid UTF-8 (Latin-1 bytes on a Linux host) is left
out of a listing, not shown with a replacement character the guest could not
open, and cannot be looked up by a name the guest sends.

A host can spell an accented letter as two characters, the letter and a
combining mark: macOS commonly lists `ñ` as `n` followed by U+0303. On its way
to a disk image such a pair becomes the one Latin-1 character it stands for,
so `Copy` from a host volume to a mounted image writes `españa.country` with
the byte `0xF1` whichever way the host has it, and a name given either way
finds the file there.

Three limits. A name that happens to be valid UTF-8 is taken as UTF-8 even on a
disk image, so the two Latin-1 bytes `0xC3 0xA9` (`Ã©` on an Amiga) are read as
`é` and reach the disk as `0xE9`; likewise a letter followed by the two bytes
of a combining mark (`c 0xCC 0xA7`, `cÌ§` on an Amiga) is read as the accented
letter, `ç`. The text of a command line given to
`System()` or `Execute()` is carried to the command as text, so a Latin-1
argument reaches it as UTF-8. And a host volume lists names to the guest as
UTF-8, so a Latin-1 name made there comes back as its UTF-8 spelling.

## Amiga path syntax

An Amiga path is `[Vol:]component[/component...]`:

- A path containing `:` splits into a volume/assign name (before the
  `:`) and the rest of the path (after it). A colon with nothing
  before it (`:work`) means "root of the current volume" — the current
  directory's own volume/assign name is reused.
- A path with no `:` at all is relative to the current directory
  (`--cwd`, or wherever the guest last set it via `CurrentDir()`).
- The rest of the path is split on `/`. A non-empty component descends
  into that subdirectory. An **empty** component — from a leading `/`,
  a doubled `//`, or (for a relative path) any `/` before the first
  non-empty component — pops one level, i.e. means "parent directory".
  This is the real AmigaOS convention: `/` plays the role Unix gives to
  `..`, so `Vol:a/b//c` means `Vol:a/c` (from `a/b`, `//` pops back up
  to `a`, then descends into `c`). A step that climbs *above* the
  volume root fails like a missing object — the root has no parent
  (verified against a real FFS partition in
  [amitools PR #7](https://github.com/AmigaPorts/amitools/pull/7)'s
  writeup). The root of an *assign* is not a volume root: with `C:`
  assigned to `SYS:C`, `C:/` is `SYS:` (and `ParentDir()` of a lock on
  `C:` is a lock on `SYS:`); only climbing above the real volume root
  fails. Paths reported back to the guest (`NameFromLock()` and
  friends) are canonical: parent steps collapsed, and named from the
  volume the object is on, in its configured spelling, as on an Amiga:
  a lock on `C:` is `SYS:C`, and one on `PROGDIR:` names the program's
  directory. A path that starts with a volume keeps it, also when
  another volume maps the same host directory. An object on a mounted
  disk image is named from its device name, as above, and a file the
  runtime generates keeps the path it was reached by.

## Mapping a volume directly: `-V`

```sh
volamos -V SRC:/home/me/project fixtures/hello
```

`SRC:` now resolves straight to `/home/me/project` on the host. Give
`-V` multiple times to map several volumes in one run:

```sh
volamos -V SRC:/home/me/project -V DEST:/tmp/out fixtures/hello
```

## Assigning a name to one or more Amiga paths: `-a`

`-a NAME:target[+target...]` maps a logical name onto one or more
*Amiga* path targets (each itself an already-mapped volume, another
assign, or a subdirectory of one) — not a host path directly. This is
the real `ASSIGN NAME: target1 ADD target2 ...` idiom: a single
logical name a guest program can reference, backed by a search order
across multiple real locations.

```sh
volamos -V SYS:/home/me/amiga -a LIBS:SYS:libsA+SYS:libsB fixtures/hello
```

Here `LIBS:` searches `SYS:libsA` first, then `SYS:libsB`, for any
path a guest program opens under `LIBS:`.

**Search order** (for reading/opening an existing file — `Open`,
`Lock`, `Examine`, ...): each target is tried in list order, and the
first one where the remaining path actually resolves wins. **Creating**
a new file (`Open(..., MODE_NEWFILE)`, `CreateDir`) always uses the
*first* target only — a multi-assign never searches to decide where a
brand-new file goes, matching `vamos`'s own behavior.

An assign target can itself be another assign, resolved recursively —
useful for layering (`SUBLIBS:` -> `LIBS:sub` -> `SYS:libs/sub`). A
cycle (an assign that, through however many levels, ends up
referencing itself) is detected and reported rather than looping
forever.

## Setting the initial current directory: `--cwd`

```sh
volamos -V SRC:/home/me/project --cwd SRC:subdir fixtures/hello
```

Default, if `--cwd` isn't given: the host's current directory, so a relative
name given to a program means what it does in a shell. It is reached through a
volume that covers it (`WORK:src/foo`), or, if none does, through a volume
`WORK:` made for it. If you have a `WORK:` of your own, or with
`--no-defaults`, the old default applies instead: the first `-V` volume's root
if any `-V` was given, else the first `-a` assign's root, else `root:`
(relying on `--auto-assign` to resolve it).

## Catch-all fallback: `--auto-assign`

```sh
volamos --auto-assign /home/me/amiga-volumes fixtures/hello
```

Any volume/assign name volamos doesn't otherwise know about resolves
to `<HOSTDIR>/<NAME>` automatically — so `LIBS:`, `SYS:`, `T:`, or
whatever names a guest program happens to reference all just work as
subdirectories of one fallback root, without needing an explicit
`-V`/`-a` for each one. This mirrors `vamos`'s own auto-assign
fallback. Without `--auto-assign` configured, referencing an unknown
volume/assign name is a clean `IoErr()`, not a crash.

The name must be a single plain directory name: one containing `/`,
or equal to `.` or `..`, is refused, so a guest can't use
`--auto-assign` to reach outside `<HOSTDIR>`. For the same reason a
guest can't create a file, directory or soft link named `.` or `..`.

## Standard defaults

Without any config at all, these names already resolve (issue #43):

| Name | Kind | Points at |
|---|---|---|
| `SYS:` | volume | `<VOLUMES_DIR>/sys` (default `~/.volamos.d/volumes/sys`) |
| `C:` | assign | `SYS:C` |
| `S:` | assign | `SYS:S` |
| `LIBS:` | assign | `SYS:Libs` |
| `DEVS:` | assign | `SYS:Devs` |
| `ENVARC:` | assign | `SYS:Prefs/Env-Archive` |
| `RAM:` | volume | a fresh, unique, per-process temp directory |
| `T:` | assign | `RAM:T` |
| `ENV:` | assign | `RAM:env` |

`SYS:`'s host directory (and its standard `C`/`S`/`Libs`/`Devs`/
`Prefs/Env-Archive` skeleton) is created on first actual use and
persists across runs, exactly like an explicit `-V`. `RAM:`'s
directory is also created lazily, but is unique to this process and
removed automatically once it exits — never shared between concurrent
`volamos` instances, and never surviving one.

An explicit `-V`/`-a` for any of these names overrides the matching
default entirely, the same "higher-precedence source wins" rule as
`-V`/`-a` against a config file. This is deliberately useful with a
real Workbench disk image: `-V SYS:~/amiga/wb31` brings that volume's
*own* real `C:`/`Libs:`/`Devs:`/`S:` along with it automatically,
since those are assigns that resolve relative to whichever `SYS:` is
actually configured — the synthetic default skeleton never reappears
underneath a user-supplied `SYS:`.

Unlike `vamos`'s broader auto-assign machinery (which makes *any* name
resolve somewhere), only these specific real-AmigaOS names are
covered: a genuinely unknown or typo'd volume name still fails loudly
with an `IoErr()`, matching every other case in this page. See
[CLI Reference](CLI-Reference.md#-defaults-no-defaults) for
`--defaults`/`--no-defaults`/`--volumes-dir`.

## A program's own directory

A program is started from a host path, not through a volume, so its
directory may not be under any `-V` volume. When it isn't, volamos mounts
it as a volume of its own, named after the directory (`hello` for
`./projects/hello/`; `:` and `/` become `_`, names are cut to 30
characters, and a name already taken by a volume or assign gets a `_2`,
`_3`, ... suffix). The program then has a home directory and a
`PROGDIR:`, as on a real machine, and a
[`--workbench`](CLI-Reference.md#-workbench) start can lock the
directories of the program and its project files without any `-V`.

The new volume is added last, and a directory already inside a `-V` volume
(or the host's current directory, which the guest starts in and `WORK:`
covers, see [`--cwd`](#setting-the-initial-current-directory---cwd)) is left as
it is. Names that would clash with `PROGDIR`, a DOS device (`NIL`, `CON`,
`RAW`, `PIPE`, `PRT`), or a directory `--auto-assign` already provides are
skipped with the same suffix. It is not the starting directory, except with
`--no-defaults` and nothing else configured (no `-V`, `-a`, `--cwd` or
`--auto-assign`), where there is no other volume to start in. With
`--no-defaults` and nothing configured, no volumes are set up at all, except by
`--workbench`, which needs them.

## Read-only volumes: `--read-only`

A mapped volume is normally writable: a program's `Delete`, `Rename`
or `Open(MODE_NEWFILE)` acts on the real host directory. To try a
program you don't know against files you care about, make the volume
read-only:

```sh
volamos -V WORK:/home/me/project --read-only WORK some-tool
```

On a read-only volume the program can still open, read, list and
examine anything. Every call that would change something fails with
`ERROR_DISK_WRITE_PROTECTED` (214), "Disk write protected", as on a
write-protected floppy:

- creating, deleting or renaming files, directories and links, and
  hard-linking to a read-only file from elsewhere;
- opening a file with `MODE_NEWFILE` (an existing file is not
  truncated), or with `MODE_READWRITE` when it doesn't exist yet;
- writing to, or changing the size of, an existing file, which opens
  normally for reading with `MODE_OLDFILE` or `MODE_READWRITE`, as on a
  write-protected disk under Kickstart 3.1;
- `SetProtection`, `SetComment`, `SetFileDate` and `SetOwner`, and the
  packets behind them;
- global variables (`SetVar` with `GVF_GLOBAL_ONLY`) when `ENV:` is on
  it, and icons written with `PutDiskObject`.
- a soft link whose target doesn't exist yet counts as the place it
  points at, so creating the target through it fails the same way, and
  a link can't be made with, or renamed to, a name ending `.uaem` in any
  case (the metadata sidecars are never visible to the program, and one
  that is a link is never written or read).

Whatever the volume's mode, the root of a volume (`SYS:`, `WORK:`) can't
be deleted, renamed, or given new protection bits, a comment or a date;
those calls fail with `ERROR_OBJECT_WRONG_TYPE` (212), even when something
holds a lock on it.

`Info`, and real `C:Info`, report the volume as "Read Only". For a
read-only assign inside a writable volume, `Info` on a lock there
reports write-protected, while `C:Info`'s table, which asks about the
whole volume, still shows it "Read/Write".

`NAME` can be any volume or assign, given with or without its colon,
including the standard defaults: `--read-only SYS` protects the default
`SYS:` volume and with it `C:`, `S:`, `LIBS:` and the other assigns onto
it. A read-only assign protects the directories it points at, not the
rest of the volume they are on: `--read-only LIBS` leaves `SYS:` writable
apart from `SYS:Libs`. Give `--read-only` more than once for several
names; in a `.volamos` file, use one `READ_ONLY=NAME` line each.

Protection belongs to the host directories `NAME` stands for when
volamos starts, however the program reaches them. A writable volume
whose root contains a read-only one can't be used to write inside it,
and nor can a symbolic link into it. A name that doesn't resolve is an
error at startup.

## Metadata sidecars: `--no-sidecars`

A host file has no place for the protection bits, comment and date AmigaDOS
keeps, so `SetProtection`, `SetComment` and `SetFileDate` (`Protect`,
`Filenote`, `Touch`, `Copy CLONE`) write them to a one-line
`<name>.uaem` file beside the object, the convention FS-UAE, Amiberry and
Copperline share. `Examine`, `ExNext`, `ExAll` and `MatchFirst` read it back,
`Delete` removes it and `Rename` moves it. The program never sees the `.uaem`
files in a directory listing. The format has no field for a file's owner, so
`SetOwner` to anything but 0 [fails](Supported-Libraries.md#doslibrary) on a host
volume.

They end up in the host directory, which a project or a git tree may not want.
`--no-sidecars NAME` turns them off for the volume or assign `NAME` (given
with or without its colon), or for everything with `--no-sidecars '*'`;
repeat it for several names, or use one `NO_SIDECARS=NAME` line each in a
`.volamos` file. Where they are off:

- an existing `.uaem` is not read: protection reads `0`, the date is the host
  file's modification time and there is no comment;
- `SetProtection`, `SetComment` and `SetFileDate` succeed and store nothing, so
  a tool that sets them keeps working, but what it set is gone: a later `List`
  does not show it (the date still moves the host file's modification time);
- none is created, and `Rename` and `Delete` leave an existing one where it is.

Like [`--read-only`](#read-only-volumes-read-only), it belongs to the host
directories `NAME` stands for, so `-a SRC:/home/me/project/src --no-sidecars
SRC` covers that tree and nothing else, and a `.volamos` file in a project
directory gives that project its own setting.

## Case sensitivity

Real AmigaOS filesystems are case-insensitive; most host filesystems
(macOS's default, and Linux) are case-sensitive. volamos matches each
path component against a real directory listing on the host,
preferring (in order): an exact-case match, else a *unique*
case-insensitive match, else — if there are multiple case-insensitive
matches for the same name — a deterministic (byte-sorted) tie-break.
Creating a new file/directory that doesn't exist yet preserves
whatever case the guest program asked for, rather than erroring.

## Next steps

- [CLI Reference](CLI-Reference.md) for the exact flag syntax.
- [Supported Libraries](Supported-Libraries.md) for exactly which
  `dos.library` path-based calls this filesystem model backs.
