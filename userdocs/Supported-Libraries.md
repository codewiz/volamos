# Supported Libraries

volamos reimplements library calls at the API boundary — it doesn't
run real `.library` files, it intercepts the `jsr` through a library
base and services the call with native Rust code. This page lists
what's implemented today. If a guest program calls something not
listed here, volamos fails loudly with a diagnostic naming the exact
library and function, rather than silently misbehaving — that's a real
gap, not a bug in your program, and worth filing an issue for.

`--libs-dir HOSTDIR` is an escape hatch from this: any library whose
filename (matching the Amiga library name exactly) is found in
`HOSTDIR` loads and runs as real 68k code instead, for the whole run.
It loads once: later opens of the same name open the loaded copy again,
as on AmigaOS. Useful for benchmarking a real library against this runtime's own
implementation, or testing a replacement library (e.g. a custom
`graphics.library`) against real guest programs. Opt-in only; see the
Changelog.

`dos.library` and `exec.library` are the exceptions: volamos always uses its
own, whether the file is in `HOSTDIR` or in `LIBS:`, and prints a warning if
`HOSTDIR` has either. The `Libs:` of an AmigaOS
3.2 installation can contain a `dos.library`, a Kickstart module that
`LoadModule` puts in place of an older ROM's, and it cannot run without a
booted Kickstart around it.

To run a real `68040.library`/`68060.library` (their FPSP, in place
of the built-in emulation), see [`--cpu-library`](CLI-Reference.md#-cpu-library-file).

## dos.library

- File I/O: `Open`/`Read`/`Write`/`Seek`/`Close`/`SetFileSize`,
  `Input`/`Output`, `IoErr`/`SetIoErr`.
- A [volume held in a disk image](Volumes-and-Assigns.md#disk-image-volumes)
  (`-D IMAGE,mount=NAME`) answers `Lock`/`UnLock`/`DupLock`/`ParentDir`/
  `SameLock`, `Examine`/`ExNext`, `Open`/`Read`/`Write`/`Seek`/`Close`,
  `CurrentDir`, `NameFromLock`, `Info`, `LoadSeg`, `CreateDir`, `DeleteFile`,
  `Rename`, `SetProtection`, `SetComment`, `SetFileDate` and `SetOwner` from the image's OFS
  or FFS, and `MatchFirst`/`MatchNext`, `ExAll`, `ExamineFH`, `ParentOfFH` and
  `DupLockFromFH` scan and describe it. `Inhibit`, `Format` and `Relabel` act
  on the whole volume (and fail with 209 on a host one). `MakeLink` and
  `ReadLink` work on its hard and soft links, which are followed within the
  volume. Notification is not routed there yet.
- Consoles: `Open("*")`, `CONSOLE:`, and `CON:`/`RAW:` (with or without a
  window specification, e.g. libnix's `CON://///AUTO/CLOSE/WAIT`) all
  return the process's own `Output()` handle, which is the host's
  console: writes go to stdout, reads come from stdin. There are no
  windows, so the specification is ignored. `GetProgramName` and
  `SetProgramName` fail (`DOSFALSE`) in a process with no CLI, as under
  [`--workbench`](CLI-Reference.md#-workbench).
- `SetMode` and `WaitForChar` on the console, when stdin is a terminal.
  `SetMode(fh, 1)` puts the host terminal in raw mode and `SetMode(fh,
  0)` puts it back (mode 2, the V47 medium mode, is treated as cooked),
  so a REPL with its own line editing needs no `stty` wrapper. As on the
  Amiga's `RAW:`, every key arrives on its own with no Return, nothing is
  echoed, Return arrives as `CR` (`0x0d`), and `Ctrl+\` and `Ctrl+Z`
  arrive as bytes. `Ctrl+C`, `Ctrl+D`, `Ctrl+E` and `Ctrl+F` are breaks,
  not input: they raise `SIGBREAKF_CTRL_C`, `_D`, `_E` and `_F` on the
  main task, whether or not the guest is reading, so a guest that wants
  `Ctrl+D` as a key has to watch for the signal, as it would on an
  Amiga; a `Wait` for one of them with nothing else to wake it waits for
  the terminal rather than failing as a deadlock. A break reaches the
  guest at its next library call, so a guest blocked in `Read` sees it when the read
  returns; a second `Ctrl+C` forces the exit. Output is untouched, so
  `LF` still starts a new line. `WaitForChar(fh, timeout)` waits up to
  `timeout` microseconds (unsigned, so `-1` is about 71 minutes) for a
  key and answers `TRUE` if one is there. Volamos puts the terminal back
  as it found it however it ends: a normal exit (even with the guest
  still raw), a failed run, or a host `SIGTERM` or second `Ctrl+C`. A
  guest that sends `ACTION_SCREEN_MODE` or `ACTION_WAIT_CHAR` to the
  console as a raw packet gets the same: there is one console, the host's,
  so the packet acts on that one whichever handle's port it was sent to.
  When stdin is not a terminal (a pipe, CI) nothing changes: `SetMode`
  succeeds and does nothing, `WaitForChar` answers `FALSE` at once, and
  `ACTION_SCREEN_MODE` is an action not known. On Windows there is no
  terminal control, so that is always the case.
- The calls an AmigaDOS Shell needs, so that a real Shell runs under
  [`--shell`](CLI-Reference.md#-shell): `CliInitRun`, which initialises the
  process's `CommandLineInterface` from the startup packet as a console
  shell (input and output the host console, prompt `%N> `, fail level 10;
  it returns `FN_VALID | FN_USERINPUT`); `SetCurrentDirName`,
  `SetPrompt` and `GetPrompt`, which keep the directory name and prompt in
  that structure; `ReadItem`, over a
  `CSource` or the `Input()` stream, with `ReadArgs`' quoting and `*`
  escapes; and `ReplyPkt`. The resident segment list is real:
  `AddSegment` copies the name into a `struct Segment`, `FindSegment`
  compares names case-insensitively and finds regular entries (positive
  use count) or system and internal ones (negative) by the `system` flag,
  and `RemSegment` refuses system and internal entries and ones in use.
  `RunCommand` accepts the segment of an internal command registered that
  way (a Shell's built-ins), and nothing else `LoadSeg` did not make.
  `Fault` knows the Shell's own message codes (-100 and below: `Unknown
  command`, `Process %N ending`, ...). The list's head is host state: a
  guest that walks `dl_Root->rn_Info->di_ResList` itself would not find
  it. `LV_ALIAS` variables are not supported.
- `PIPE:` — named in-memory channels, as libnix's `pipe()` needs:
  `Open("PIPE:name", MODE_NEWFILE)` opens the write end and
  `MODE_OLDFILE` the read end (either may come first). A `Read` waits
  for data and returns 0 once every writer has closed; a `Write` waits
  while the 4096-byte buffer is full; both ends work from different
  tasks, through `Read`/`Write` and the buffered-stdio calls
  (`FGetC`/`FGets`/`FRead`/`FPutC`/`FWrite`/`FPuts`/`PutStr`/`Printf`/...)
  alike. There are no buffer-size/flag suffixes on the name and no
  `MODE_READWRITE`.
- A `FileHandle` the program made itself, whose `fh_Type` is a `MsgPort`
  it serves, is a handle with a guest DOS handler behind it, as on a real
  system (`bebbosshd` does this for the streams of the command it runs).
  `Read`, `Write` (and the buffered calls that use them), `WaitForChar`,
  `SetMode` and `Close` on it send `ACTION_READ`, `ACTION_WRITE`,
  `ACTION_WAIT_CHAR`, `ACTION_SCREEN_MODE` and `ACTION_END` to that port and
  block the calling task until the handler answers with `ReplyPkt()` (or its
  own `PutMsg()`), with `dp_Arg1` = `fh_Arg1`, the buffer and length in
  `dp_Arg2`/`dp_Arg3`, and `dp_Port` the calling process's `pr_MsgPort`, so a
  handler that tells clients apart by it can. A handler that is the caller's
  own task is a reported deadlock, not a hang. `Seek`, `Flush` and the other
  packets are not sent, and `Close` does not free the handle (the program
  made it). Checked against Kickstart 3.1 in Copperline with
  `fixtures/guesthandler`.
- `SystemTagList` with `SYS_Asynch`, as libnix's `popen()` uses it:
  the command runs as a process of its own *inside* the same run, so it
  can share `PIPE:` channels with the caller. It gets `SYS_Input`/
  `SYS_Output`/`SYS_Error` as its standard handles (and closes them when
  it ends), a real CLI so `GetProgramName` and `argv[0]` work, and
  `NP_ExitCode`/`NP_ExitData` are honored, with the command's return
  code in `cli_ReturnCode`. The command is looked up in the current
  directory, then the [`--path`](CLI-Reference.md#-path-dir) directories, then `C:`, so run from the program's own directory (e.g.
  `-V WORK:. --cwd WORK:`) if the command is the program itself. A
  synchronous `SystemTagList` still runs the command in a separate
  nested run, with `SYS_Input`/`SYS_Output` read but not acted on, unless one of
  them is a handle a guest handler serves (above): the command then runs as a
  process of the same run with those streams, the caller waits for it and gets its
  return code (`bebbosshd`'s commands, whose output reaches the SSH channel). A command
  started that way can start commands of its own (`sc` runs `slink`, under
  `smake`), up to 8 levels deep; past that `System()` fails with `-1`, so a
  program that runs itself ends rather than overflowing the host's stack. The
  command path ([`--path`](CLI-Reference.md#-path-dir)) is passed down each level.
- `Run`, in a `System()`, `SystemTagList()` or `Execute()` command line:
  `Run >NIL: <NIL: OPELIM:Master` starts the command as a process of its own
  inside the run (as `SYS_Asynch` does) and returns 0 at once, with no
  `C:Run` needed: a real Kickstart 3.1 and 3.2 have `Run` in ROM, and it
  comes before any `Run` on disk here too. The line's redirections are taken
  off (`>file`, `>>file`, `<file` and `NIL:`, in any order, in any case of
  `Run`, split as the Shell splits a line), the command gets the rest as its
  arguments, its input is `NIL:` unless `<file` says otherwise and its output
  is the `SYS_Output` (or `Execute`'s output) it was given, the console
  without one, unless `>` says otherwise.
  Not there: the `[CLI n]` a real `Run` prints (nothing here numbers
  CLIs), and a command that can't be found is a note on stderr, not the new
  process's message; `System()` is 0 either way, as on Kickstart.
- Redirection in any other `System()`, `SystemTagList()` or `Execute()` command
  line, as the Shell does it (the `SystemTagList` autodoc: "Normal Shell
  command-line parsing will be done including redirection"): `>file` creates or
  truncates, `>>file` appends, `<file` is the input and `NIL:` discards or
  empties, outside double quotes (a quoted `">"` is an argument), written
  `prog>file` or `> file`; the command gets the rest of the line unchanged. A
  stream not redirected is the call's `SYS_Input`/`SYS_Output`/`SYS_Error` if
  given, else the caller's own (a command's error stream is not redirected by
  `>`). A redirected command runs as a process of the same run, like the
  guest-handler case above, and the caller waits for it (`Execute()` answers
  `DOSTRUE` once it ran, whatever it returned). A name missing after an operator
  fails `SystemTagList()` with `-1` and `IoErr` 116 (`Execute()` with `DOSFALSE`), and
  a file that cannot be opened fails it with its own error. Only redirection: `;`, `if` and the Shell's other line syntax
  are not parsed.
- Locks and directory traversal: `Lock`/`UnLock`/`DupLock`/
  `DupLockFromFH`/`OpenFromLock`/`Examine`/`ExamineFH`/`ExNext`/`ExAll`/
  `ExAllEnd`/`CurrentDir`/`ParentDir`/`ParentOfFH`/`SameLock`/`SameDevice`/
  `ChangeMode`/`NameFromLock`/`GetCurrentDirName`.
  `SameDevice` is true for two locks `SameLock` finds on one object or one
  volume (the leading name of their paths), and false otherwise, including for
  one directory reached under two different assign names; the autodoc allows
  that ("as far as Dos can determine"). It has not been compared with a real
  Kickstart.
  On a host directory, `fib_DiskKey` is the host's inode number folded to
  32 bits, different for each file and directory as the header block is
  on FFS, so the `st_ino` a libc `stat()` returns tells files apart.
  On a host volume, a file that is open with `MODE_NEWFILE`, or with
  `OpenFromLock` on an exclusive lock, can't be locked, opened, deleted or
  renamed, nor its protection bits, comment or date set: these fail with
  `ERROR_OBJECT_IN_USE`, unless `ChangeMode` made the handle's lock shared.
  This matches FFS on Kickstart 3.1 (tested under Copperline); on
  `RAM:`, Kickstart 3.1 lets a program rename the file and set its protection
  bits, comment and date.
  `ExAll` honours both `eac_MatchString` and `eac_MatchFunc`: a guest
  `struct Hook` is called for each entry once it is filled in (`A0` the hook,
  `A1` the `ExAllData`, `A2` a pointer to the `ED_*` type; `D0.W` the answer),
  on a host directory and on a disk-image volume alike, and may make library
  calls of its own.
- Filesystem links and record locking: `MakeLink`/`ReadLink` (real host
  symlinks/hard links — see the Changelog's 0.11 entry for the scope
  this covers; `ReadLink` gives a target inside a volume as the Amiga name,
  `SYS:orig.txt`, and one outside every volume as the host stored it), `LockRecord`/`LockRecords`/`UnLockRecord`/
  `UnLockRecords` (always-succeeds stubs — this runtime models no real
  concurrency).
- File owners: `SetOwner` on a disk-image volume stores the user and group id,
  and `Examine`, `ExNext` and `ExAll` return them. A host directory has nowhere
  to keep one, so there the owner always reads as 0, `SetOwner` to 0 succeeds,
  and to anything else fails with `ERROR_ACTION_NOT_KNOWN` (209), as on
  AmigaOS's own `RAM:`. An `ACTION_SET_OWNER` packet sent straight to a host
  volume succeeds without storing anything.
  Through a hard or soft link on a disk-image volume, `SetOwner`,
  `SetProtection` and `SetFileDate` change what the link names, as Kickstart
  3.1's FFS does.
- File comments and `Open` on directories: `SetComment` refuses a comment
  longer than 79 characters (`ERROR_COMMENT_TOO_BIG`, the size of
  `fib_Comment`), and `Open(…, MODE_OLDFILE)` of a
  directory fails with `ERROR_OBJECT_WRONG_TYPE`, as on AmigaOS.
- Pattern matching: `MatchFirst`/`MatchNext`/`MatchEnd`/`ParsePattern`/
  `MatchPattern`(`NoCase`). A scan follows Kickstart 3.1's rules, checked
  against it: wildcards may stand in any part of a path
  (`List DH0:#?/f#?`), a directory is reported again with `APF_DIDDIR`
  after its contents (setting `APF_DODIR` again on that report enters it
  again, so clear it), and an `ap_Buf` too small for the path fails
  with `ERROR_BUFFER_OVERFLOW`. `APF_DODIR` set before `MatchFirst` on a
  plain name scans the directory the name is *in*, as on the real system,
  and `APF_DOWILD` has no effect. A wildcard character in any name of the
  path, a directory's too, has to be quoted with `'` (`Work:Foo '(old')/x`).
  With an assign to several directories only the first is searched for a
  name directly after the colon, though `Lock` searches them all. `IsFileSystem` looks only at the device part of the
  name. Matching is bounded (a work and nesting
  limit per match): a pathological pattern or a huge input with a
  nested repeat reports "no match" instead of hanging or crashing the
  host.
- Argument parsing: `ReadArgs`/`FreeArgs`/`FindArg` (the standard
  `ReadArgs` template syntax every real `C:` command uses, including
  keywords with any number of `=`-separated names and a host
  `KEY=value` argument matching the keyword `KEY`; a bare argument goes
  to the next slot not already filled by its keyword, and a surplus one
  is `ERROR_TOO_MANY_ARGS`, both checked against real Kickstart 3.1);
  `ReadArgs(NULL)`
  reads the command line from the process's `Input()` buffer, the way
  `RunCommand` actually populates it.
  A command line of a single `?` prints the template and `: ` to `Output()`
  and reads a new command line from `Input()` (asking again for another
  `?`; an empty answer or end of input fails a required argument with error
  116), as Kickstart 3.1 does. `RDA_ExtHelp` is not implemented.
- Environment variables: `GetVar`/`SetVar`/`DeleteVar`/`FindVar`, backed by
  a real, directory-mapped `ENV:` volume. Each local (`LV_VAR`) variable
  has a guest `struct LocalVar` in its process's `pr_LocalVars`, sorted by
  name, which libnix's startup reads to build `environ` and `FindVar`
  returns; a later `SetVar` updates it in place and `DeleteVar` unlinks
  and frees it. An `LV_ALIAS` lookup reports "not found". clib2's
  `setenv()`/`putenv()` need `FindVar`. A program started with `System()`,
  `Execute()` or `CreateNewProc()` gets a copy of its caller's local
  variables, unless the tag list has `NP_CopyVars, FALSE`. Changes it
  makes to its copy don't reach the caller.
- Date/time: `StrToDate`/`DateToStr`/`DateStamp`/`CompareDates`/`Delay`.
- Process/CLI: `Cli`/`GetProgramName`/`SetProgramName`/`MaxCli`/
  `GetArgStr`/`SetArgStr` (`pr_Arguments`, the same buffer startup
  code's `A0` points at)/`AllocDosObject`/`FreeDosObject`
  (`DOS_RDARGS`, `DOS_EXALLCONTROL`, `DOS_FIB`, and `DOS_FILEHANDLE` —
  a real `FileHandle`, the same allocation `Open` itself uses).
- `Input()` and `Output()` are interactive, as a console's are: `IsInteractive()`
  is `TRUE` and `fh_Port` is `DOSTRUE` (`-1`) as on Kickstart 3.1 and 3.2
  (a file's is `0`). Some C runtimes ask for `-1` exactly -- SAS/C's
  `getch()` waits for a reply to a packet it never sent when it finds any
  other non-zero value -- so a door game that reads single keys needs it.
- A `FileHandle` a program builds from another's fields -- a new one from
  `AllocDosObject(DOS_FILEHANDLE)` with `fh_Port`, `fh_Type` and `fh_Arg1`
  copied, as libnix's `posix_spawn()` makes for its child's standard
  handles -- is the file it copies, as on AmigaOS, where a handler knows
  a file by its `fh_Arg1`. `Read`, `Write`, `Seek`, `FPuts`, `FGetC`,
  `VFPrintf` and the other calls that take a handle use the original, so a
  copy shares its position, and `PutStr`, `VPrintf`, `WriteChars` and
  `PrintFault` write to a copy that is the process's `Output()`
  (`pr_COS` or `SelectOutput`). A struct whose `fh_Arg1` names no open
  handle is still no handle. `Close` is not forwarded: a copy is freed with
  `FreeDosObject`, as `posix_spawn()` does, and closing the original is its
  owner's call.
- `StartNotify`/`EndNotify`: `StartNotify` always fails cleanly with
  `ERROR_ACTION_NOT_KNOWN` (no filesystem-change notification
  machinery exists in this runtime at all) rather than crashing the
  run as an unhandled call; real callers that treat a failed
  `StartNotify` as "no notifications, poll instead" (e.g.
  `ixemul.library`'s `ENV:` watch) work unaffected. `EndNotify` always
  succeeds.
- Packet-level file I/O: a program that bypasses the library calls
  above and sends raw `DosPacket`s straight to a handler's message
  port (the real AmigaOS idiom some runtime libraries use, e.g.
  `ixemul.library`) is answered the same as the library calls:
  `ACTION_READ`/`ACTION_WRITE`/`ACTION_SEEK`/`ACTION_END`,
  `ACTION_LOCATE_OBJECT` (`Lock`), `ACTION_FINDINPUT`/
  `ACTION_FINDOUTPUT`/`ACTION_FINDUPDATE` (`Open`), `ACTION_EXAMINE_FH`,
  `ACTION_READ_LINK`, `ACTION_CREATE_DIR`/`ACTION_DELETE_OBJECT`/
  `ACTION_RENAME_OBJECT`/`ACTION_MAKE_LINK` (hard and soft),
  `ACTION_SET_PROTECT`/`ACTION_SET_DATE`/`ACTION_SET_OWNER`/
  `ACTION_SET_FILE_SIZE`, `ACTION_WAIT_CHAR`, and
  `ACTION_DISK_INFO`/`ACTION_INFO`/`ACTION_IS_FILESYSTEM` sent to a
  volume's own task. Every open file's `fh_Type`, every lock's `fl_Task`
  and `GetDeviceProc`'s `dvp_Port` point at the same synthetic
  filesystem handler port, so a caller that resolves it itself (as `ixemul.library`'s `__plock()` does)
  reaches it too. `GetDeviceProc`'s `dvp_Lock` is what the name is
  relative to: the volume (or assign) root for a `Vol:`-qualified name,
  the current directory for a bare or relative one (checked against real
  Kickstart 3.1; real Kickstart returns a `NULL` lock for a device,
  where volumes here share one port and the root lock identifies the
  volume). Any other packet type fails cleanly with
  `ERROR_ACTION_NOT_KNOWN`; an unknown action's `Res1` is `DOSFALSE`,
  not `-1`, matching real `dos.library` for callers that read it as a
  boolean.

  The console handler (`pr_ConsoleTask`, and the `fh_Type` of the
  default `Input()`/`Output()` handles) has a port of its own. It takes
  the same packets, but `ACTION_DISK_INFO` describes the console, as on
  real Kickstart 3.1: `id_DiskType` is `CON\0`, or `RAW\0` in raw mode.
  Every other field is 0, including the `Window` pointer real Kickstart
  puts in `id_VolumeNode`, since the console is the host's terminal and
  has no window. LhA 2.15 asks for that window.

  `DoPkt` answers that same full set — it is just the library call
  that builds and sends the packet for you — provided the port names
  something that answers packets here (a volume's task, or one of the
  two handler ports above). A name carrying its own device part works with or
  without it, as on real hardware, where `dos.library` passes the name
  through as written and the handler skips up to the first `:`. A port
  this runtime doesn't recognize still gets `ERROR_ACTION_NOT_KNOWN`
  rather than silent service.
- Errors: `Fault`/`PrintFault` render the standard AmigaDOS message,
  and `ErrorReport` always answers `DOSTRUE` — "cancel". There is no
  Intuition screen to put a Retry/Cancel requester on, and the autodoc
  makes cancel the documented answer when the requester can't be put
  up (or `pr_WindowPtr` is `-1`, or the code isn't one it has a
  requester for); `DOSFALSE` would tell the caller to *retry* an
  operation that cannot start working. `IoErr()` is set from the code
  only for the codes real `ErrorReport` has a requester for, which is
  the documented behaviour of every version volamos targets rather
  than an omission — a caller needing the general case is documented
  to `SetIoErr(code)` first.
- Path strings: `SplitName` (alongside `AddPart`/`FilePart`/`PathPart`).
  `PathPart` keeps a device name's colon, as Kickstart 3.1 does: the
  directory of `W:test.db` is `W:`, and a name with no directory gives
  an empty one.
- Formatted output: `VPrintf`/`VFPrintf` (C `printf` directives) and
  `VFWritef`/`FWritef` (the BCPL set: `%S %Tw %C %Ow %Xw %Iw %Uw %N %$`,
  with `w` one base-36 digit). Any other `%c` prints `c` and takes no
  argument, as on real Kickstart 3.1, which is also what the checked
  behaviour of `%X`/`%O` (zero-padded, low digits kept, hex uppercase)
  and `%I`/`%U` (space-padded, never truncated) comes from.
- The `DosList`: `LockDosList` and `AttemptLockDosList` (which nest, as on AmigaOS; the list is never busy here)/`UnLockDosList`/
  `FindDosEntry`/`Info`.
  `Info` and `ACTION_DISK_INFO`/`ACTION_INFO` report the real size and
  free space of the host filesystem behind the volume (in 512-byte
  blocks, larger when a huge disk would overflow a 32-bit block count),
  so two volumes on the same host disk show overlapping capacity. Where
  the host can't be asked (non-Unix), a fixed 100,000-block disk is
  reported instead. `id_DiskState` is `ID_WRITE_PROTECTED` on a
  [read-only volume](Volumes-and-Assigns.md#read-only-volumes-read-only)
  and `ID_VALIDATED` otherwise, and `id_VolumeNode` points at a
  `DosList` node naming the volume, which real `C:Info` needs to show
  a disk at all.
- `LoadSeg`/`UnLoadSeg` (real `BPTR` seglists), `RunCommand`, and
  `SystemTagList`/`System`/`Execute` for tools that shell out to
  another guest program. The command name may be in double quotes, and the
  command gets the rest of the line unchanged, quotes included, as on
  AmigaOS. Overlay executables (`HUNK_OVERLAY`) load node
  by node through the overlay manager's `LoadSeg(NULL, table, fh)`; a
  node can be `UnLoadSeg`ed when a sibling displaces it, and unloading
  the root frees every loaded node, the overlay tables, and closes the
  overlay file. An overlay executable runs from
  `System()`/`Execute()` too, from a host directory or a volume mounted from a
  [disk image](Volumes-and-Assigns.md#disk-image-volumes) (a nested command
  used to be loaded flat, so its overlay manager found no file handle).
  `RunCommand` returns with the caller's `D2-D7` and `A2-A5` as they were,
  whatever the command did to them, as a library call keeps them and as
  Kickstart 3.1 and 3.2 do (checked in Copperline); compiled code, such as
  libnix's `posix_spawn()`, holds its variables there across the call.
- Hunk memory flags: `LoadSeg` and overlay programs place each hunk in
  the kind of memory its size longword asks for. A `HUNKF_CHIP` hunk (data
  for the custom chips) is in chip RAM, so `TypeOfMem` on it reports a
  chip address as it would on hardware; a `HUNKF_FAST` hunk prefers fast
  RAM and falls back to any memory when there is none; the extended form
  names the `MEMF_*` attributes outright (and, like `AllocMem`, fails when
  they cannot be met); an unflagged hunk takes any memory, preferring fast
  RAM like `AllocMem(MEMF_ANY)`. A hunk that does not fit fails the
  `LoadSeg` and frees what it had allocated. The program you start from
  the command line is loaded the same way, as a seglist (each hunk a block
  with the size and next-segment longwords before it, as `LoadSeg` makes it),
  so it is placed by its own flags, and a program may walk its seglist or free
  its own segments.
- `CheckSignal`.
- `CreateNewProc` — a real second task, cooperatively scheduled
  alongside the main one (see `exec.library`'s "Tasks and signals"
  below); unblocks both the libpthread and native-toolchain thread
  models under `m68k-amigaos-gcc`. `NP_Entry` or `NP_Seglist` (one is
  required)/`NP_StackSize`/`NP_Name`/`NP_Priority`/`NP_Input`/
  `NP_Output`/`NP_Error` (and their `NP_Close*` flags)/`NP_ConsoleTask`/
  `NP_WindowPtr`/`NP_Arguments` are honored, with the defaults
  `<dos/dostags.h>` documents; the standard handles are stored exactly
  as given, unchecked, matching real DOS (AmigaPorts' libpthread passes
  a thread's slot number through `NP_Input`, not a real filehandle, and
  reads it straight back out of `pr_CIS`). `NP_Seglist` starts the
  process at the first segment of a seglist from `LoadSeg`, as
  Workbench and `WBRun`-style launchers do; a value `LoadSeg` never
  returned stops the run, naming the call. `NP_FreeSeglist` makes the
  process `UnLoadSeg` it when it ends (a seglist the guest already
  unloaded stops the run at that point); its default is `FALSE`,
  whatever `dostags.i` and the V40 autodoc say, since the NDK 3.2
  autodoc admits the documented `TRUE` was never true.

  Each process has its own current directory: it starts in a `DupLock` of its parent's (or in
  `NP_CurrentDir`'s lock as given), `CurrentDir` in one process no longer
  moves another's, and DOS unlocks it when the process ends. Its home
  directory (`pr_HomeDir`, what `PROGDIR:` resolves to) works the same way:
  a `DupLock` of its parent's, or `NP_HomeDir`'s lock as given, and
  `SetProgramDir` in one process leaves the others' alone. Local shell
  variables are per process too: a new process starts with a copy of its
  parent's (unless `NP_CopyVars` is `FALSE`), and changes in one don't
  show in the other. Each process has
  its own `IoErr()` (`pr_Result2`) across task switches: a child's failed
  call no longer changes its parent's (`RunCommand`/`SystemTagList` run on
  the calling task and share its `IoErr()`, as on real AmigaOS). Likewise
  `SelectInput`/`SelectOutput` in a child change only that process's
  `pr_CIS`/`pr_COS`, not the main task's `Input()`/`Output()`. The
  buffered standard input (what `ReadArgs` and `FGetC` read from `Input()`)
  and `GetFileSysTask`/`SetFileSysTask` (`pr_FileSystemTask`, which a new
  process copies from its parent) are per process as well; a child starts
  with `IoErr()` 0, not its parent's, and with an empty input buffer.

  `NP_Cli` gives the new process a `struct CommandLineInterface`, as on
  AmigaOS, so startup code and `Cli()` see a CLI process (without one it
  takes the process for a Workbench launch and waits for a message that
  never comes). That is how libnix's `posix_spawn()` starts its child,
  which runs the program with `RunCommand()` only if `pr_CLI` is set; the
  child returned 127 without running anything. The CLI has its own
  `cli_CommandName` (`NP_CommandName`, a C string, or the caller's),
  `cli_DefaultStack` from the process's stack size, a clear `cli_Module`,
  `cli_FailLevel` and `cli_Background` as `AllocDosObject(DOS_CLI)` sets
  them, empty `cli_SetName` and `cli_CommandFile` buffers, and a
  `cli_Prompt` that starts as the caller's. Its command path
  (`cli_CommandDir`, what `Path` shows) is `NP_Path`, a chain of locks
  the process then owns, or by default a copy of the caller's, a lock on
  each directory; a caller without a CLI has none to copy. All of it goes
  back to the heap when the process ends. The behaviour is that of the NDK
  3.2 `CreateNewProc` autodoc and AROS's `createnewproc.c`; it has not been
  checked on real hardware.
- Console task: `GetConsoleTask`/`SetConsoleTask` read and set the calling
  process's `pr_ConsoleTask`; `SetConsoleTask` returns the previous value.
  clib2's Workbench startup makes its console window the console
  task this way and then opens `CONSOLE:`. There is one console, so
  `CONSOLE:` is always the process's `Output()` handle, whatever
  `pr_ConsoleTask` holds. (Real DOS opens the console of `pr_ConsoleTask`, which stays the
  terminal when `Output()` is redirected; here a program run with `>file`
  that opens `CONSOLE:` writes to the file.)

## exec.library

- `OpenLibrary`/`OldOpenLibrary`/`CloseLibrary` — an unknown library on
  disk gets an auto-created fake base rather than failing outright
  (mirroring `vamos`); a handful of standard Workbench libraries
  (`mathtrans`, `mathieee*`, `locale`, `intuition`) are always present,
  matching real ROM-resident behavior. `CloseLibrary` of a library loaded
  from disk or added with `AddLibrary` calls its Close vector through the
  base it is given, which may be a per-opener base that its Open returned
  (`libnix4.library` returns one from each Open). Any other base is
  ignored, including a per-opener base that has already been closed.
  A library file is looked for as `LIBS:name`, then as `name` relative to
  the current directory (`OpenLibrary("Libs/x.library")` from the game's
  own directory, or a bare `x.library` that is in it), then under the root
  of `SYS:`, as a real Kickstart 3.1 and 3.2 do; a name with a volume in it
  is used as given. (A real one also treats a name that goes to a parent as
  relative to the current directory only; here a `/` at the root of a
  volume stays at the root.)
  A directory is no library: a name that is a directory under `LIBS:` (or by
  a path) opens to `NULL`, and a library file that will not load (not a
  library, or a structural fault) opens to an unimplemented stand-in that
  accepts any version, each time it is opened. A library whose vector table
  has fewer than three entries (it has no room for the Open, Close and
  Expunge vectors the runtime calls) does not load, and is treated the same.
  A library that is loaded is one copy however it is spelled, as on a real
  Kickstart 3.1: `x.library` and `LIBS:x.library` (or `SYS:Libs/x.library`)
  open the same base, with `lib_OpenCnt` 2. Names are compared with their case,
  as there: `TEST.library` is not `test.library` to the library list.
  A second task that opens a library while the first is still loading it
  (its init routine may block) waits for that load and gets the same base,
  as ramlib's one-at-a-time loading does on a real machine; a library that is
  a device (`OpenDevice`) does not wait yet.
- `TaggedOpenLibrary` (V39, a private convenience of the ROM's own
  modules; the Kickstart 3.1 Shell opens `dos.library` with it): opens a
  standard library by number, as `OpenLibrary(name, 0)` -- 1 graphics, 2
  layers, 3 intuition, 4 dos, 5 icon, 6 expansion, 7 utility, 8 keymap, 9
  gadtools, 10 workbench, from AROS's documentation of the real function.
  Any other number gives `NULL`.
- Memory: `AllocMem`/`FreeMem`/`AllocVec`/`FreeVec`/`AvailMem`
  (`AllocMem` blocks sit on exec's 8-byte boundary, and `AllocVec` keeps
  `byteSize + 4` in the 4 bytes before the block, so its result is 4 mod 8 --
  as on exec, and independent of the program's size), memory
  pools (`CreatePool`/`DeletePool`/`AllocPooled`/`FreePooled`),
  `AllocAbs` (claims memory at a given address, truncated down to an
  8-byte boundary with the size grown to still cover the range; `NULL` if
  any of it is in use or outside the heap; `FreeMem` takes the block back
  with either the returned address or the location you asked for),
  `AllocEntry`/`FreeEntry` (per-entry `MEMF_CLEAR` honoured; a partial
  failure backs out fully, the post-SetPatch/V36+ behavior, and returns
  the failed entry's requirements with bit 31 set), and the raw
  `Allocate`/`Deallocate` primitive over a real, coalescing
  `MemHeader`/`MemChunk` free list.
- Lists and nodes: `AddHead`/`AddTail`/`Remove`/`RemHead`/`RemTail`/
  `Insert`/`Enqueue`/`FindName`, plus message ports
  (`CreateMsgPort`/`DeleteMsgPort`/`PutMsg`/`GetMsg`/`ReplyMsg`/
  `WaitPort`). `CreateMsgPort` reserves a real signal bit; `PutMsg` and
  `ReplyMsg` signal the port's task with it (or, on a `PA_SOFTINT`
  port, `Cause` its `mp_SoftInt` interrupt), and `WaitPort` on an empty
  port blocks and switches to another task (a deadlock, with nothing
  else runnable and no pending timer request, fails loudly instead of
  hanging), so tasks started with `CreateNewProc` can pass messages.
  Every task but the running one is on `ExecBase->TaskReady` (able to run,
  by priority) or `TaskWait` (blocked), with `tc_State` to match (`TS_RUN`,
  `TS_READY`, `TS_WAIT`), as in real exec, so a program that walks them to see
  whether a task still exists finds it, and `FindTask("name")` searches the
  running task and then those lists. A task that has ended is on neither.
  `AddPort`/`RemPort`/`FindPort` keep a real public port list
  (`ExecBase.PortList`, ordered by priority; `FindPort` is case-sensitive and
  returns the first match), so a program and a server it starts in the same run
  (`CreateNewProc`, or `SystemTagList` with `SYS_Asynch`) can find each other
  by name. A `RemPort` of a port that is not on the list does nothing. The
  ports volamos makes for itself, such as a process's `pr_MsgPort`, are not
  public.
- Traps: `AllocTrap`/`FreeTrap` keep the task's `tc_TrapAlloc`, where
  `TRAP #15` is reserved from the start (`ExecBase.TaskTrapAlloc`), and
  `AllocTrap(-1)` hands out the highest free trap, as on AmigaOS. A CPU
  exception the program has no handler for in the vector table goes to
  the task's trap code, `tc_TrapCode`, as on exec: integer divide by
  zero, `CHK`, `TRAPV`, `TRAP #n`, illegal and Line-F instructions,
  address and bus errors, and FPU exceptions. The trap code finds the
  exception number on top of the stack, above the CPU's exception
  frame, and returns with `ADDQ.L #4,SP` and `RTE`, or passes the
  exception on to the trap code it replaced. Every task starts with
  `ExecBase.TaskTrapCode`, and `AddTask` gives a task with a NULL
  `tc_TrapCode` that one too. Where AmigaOS's default trap code puts up
  a Software Failure alert, volamos's stops the run and names the
  exception and the instruction that raised it:

  ```console
  $ volamos --cpu 68020 div0
  volamos: div0: unexpected CPU stop at 0x00003eee: 4c57 0800: integer divide by zero on 68020 (exception vector 5)
  ```

  The interrupt vectors (24-31) are not routed: volamos raises no
  interrupts.
- Tasks and signals: `FindTask`/`SetSignal`/`SetExcept`/`Wait`/
  `Signal`/`AllocSignal`/`FreeSignal`/`Forbid`/`Permit`/`SetTaskPri`,
  including host `SIGINT`/`SIGTERM` delivered to the guest as
  `SIGBREAKF_CTRL_C` (to the main task, even while a `CreateNewProc`
  task is the one running). Real cooperative multi-tasking once
  `dos.library`'s `CreateNewProc` or `exec.library`'s `AddTask` has
  started a second task: `Wait`
  genuinely blocks and switches to another runnable task instead of
  always failing loudly, `Signal` wakes a blocked task, and `Permit`
  (after `Forbid`+`SysFlags |= SFB_SAR`)/same-priority `SetTaskPri`
  voluntarily yield. A task that spins without calling the system is
  also stopped, as real exec's timer interrupt would stop it, when a
  pending timer request or `Delay` comes due — the task it wakes takes
  the CPU at once if it outranks the running one — and when its
  quantum (exec's 4 ticks, 80 ms) ends while a task of equal or higher
  priority is ready, so equal-priority tasks are time-sliced
  round-robin. `Forbid`/`Disable` hold a preemption back until the
  outermost `Permit`/`Enable`, as on real exec; a library's or device's
  own `Open`, `Close` and `Expunge` vectors are called under `Forbid` as
  real exec calls them, so a library can keep `lib_OpenCnt` with no
  locking of its own. The slice is coarse: it
  is checked between batches of instructions, never inside a library
  call, and nothing is preempted while only one task exists. `AddTask`/`RemTask` follow the NDK
  autodocs: a `struct Task` the program built itself — amiga.lib's
  `CreateTask`, the way devsoak and DiskSpeed start their helper tasks
  — is really scheduled, with `finalPC` (or, for a NULL one, exec's
  default finaliser, which is `RemTask(NULL)`) as the outermost return
  address at `tc_SPReg`, and runs at once when its priority outranks
  its creator's. `RemTask(NULL)` ends the calling task and frees the
  `MemList`s on its `tc_MemEntry` (the TCB and stack `CreateTask`
  allocated); `RemTask(task)` removes another task, waiting or not,
  and frees its `tc_MemEntry` too. The main program's own task cannot
  be removed, a `CreateNewProc` process ends through DOS rather than
  `RemTask(NULL)`, and a task still alive when the program exits ends
  with it, as a `CreateNewProc` child does. Before this, `AddTask`
  returned success without scheduling anything, so DiskSpeed's
  CPU-availability task counted nothing and it reported "No CPU Speed
  Rating"; the task now counts while the main task's `Delay` runs and
  a rating is reported. The outgoing task's `tc_Switch` and the
  incoming task's `tc_Launch` (`tc_Flags`' `TF_SWITCH`/`TF_LAUNCH`) are
  called on every switch, as real guest subroutines, matching real
  `exec.library` — real thread-local storage and newlib's per-task
  `errno` rely on this. `tc_Launch` is called as exec's dispatcher calls
  it, which `ixemul.library` needs to deliver its signals (a `SIGCHLD`
  handler, say): in supervisor mode, on the supervisor stack with the two
  return addresses of the dispatcher's `jsr`s, with `A3` = the task, `A4` =
  `ex_LaunchPoint` (the address at `ExecBase` +560), `A5` = `tc_Launch`, and
  the task's context in a frame at `tc_SPReg`. A hook can build another
  frame and leave through `ex_LaunchPoint` with `A5` pointing at it, which
  resumes the task there, as `ixemul` does to run a handler. The frame is
  the layout measured on Kickstart 3.1 for the 68020 and the 68040/68060
  (`[PC][SR][D0-D7/A0-A6]`, and a null FPU save frame in front of it on the
  68040/68060); a frame with FPU state in it is not supported and stops the
  run. `ExecBase.DispCount` counts the dispatches, and `ExecBase.IDNestCnt`/
  `TDNestCnt` (and for the hook the task's own `tc_IDNestCnt`/
  `tc_TDNestCnt`) hold the `Disable`/`Forbid` nesting, -1 outside it. A task
  that has a `tc_Launch` has it called about ten times a second while it
  runs, as on a real machine, where other tasks interrupt a running one that
  often (19 calls in 2 s measured on an A4000): that is when a signal that
  became pending while it ran is delivered.
  A task's FPU registers (`FP0`-`FP7`, `FPCR`,
  `FPSR`, `FPIAR`) are saved and restored across a switch too, and an
  exiting task's `tc_Switch` runs before its `struct Process` and stack
  are freed.
- Programs run in **user mode**, as on a real machine, with exceptions,
  `Supervisor()` routines and `tc_Launch` hooks on exec's one supervisor
  stack: a privileged instruction (`MOVE` to `SR`, `MOVEC`, `RTE`, `STOP`...)
  outside `Supervisor()` takes the privilege violation (vector 8), and an
  exception frame's stacked `SR` is the program's own. No task is switched
  out of supervisor mode, as on exec. `Supervisor()` itself pushes its frame,
  and runs its routine, on the supervisor stack, and a routine that makes
  library calls or `RTE`s elsewhere (as `ixemul`'s `longjmp()` does) works.
  The chip `MemHeader` starts at `$420` as on Kickstart 3.1, the program
  image inside it as allocated memory: `mmu.library` (`--cpu-library`'s
  MMULib 68040/68060 libraries) builds its page tables from the memory list,
  and an address outside every header would be one the program cannot run
  from. `tc_Switch` and the software-interrupt servers are still called in
  user mode, where exec calls them in supervisor mode.
- The full `SignalSemaphore` API: `InitSemaphore`/`ObtainSemaphore`/
  `ReleaseSemaphore`/`AttemptSemaphore`/`FindSemaphore`/`AddSemaphore`/
  `RemSemaphore`/`ObtainSemaphoreList`/`ReleaseSemaphoreList`/
  `ObtainSemaphoreShared`/`AttemptSemaphoreShared` (AROS semantics: a
  free semaphore obtained shared gets `ss_Owner = NULL`).
  `ObtainSemaphore`/`ObtainSemaphoreShared` genuinely block (and
  `ReleaseSemaphore` genuinely wakes) when a `CreateNewProc`'d task
  contends a semaphore another task holds — the exact shape
  libpthread's mutex/thread-table bookkeeping hits at its first lock.
  A blocked waiter is visible in the semaphore as on exec — a
  `SemaphoreRequest` on `ss_WaitQueue`, counted in `ss_QueueCount` —
  and a release hands the semaphore to waiters in arrival order.
  `ObtainSemaphoreList`/`ReleaseSemaphoreList` don't implement that
  same block-and-retry dance and still fail loudly on contention.
  `SemaphoreList` starts with the `« SetPatch »` marker semaphore a real
  system has by the time a program runs (the name is wrapped in the
  Latin-1 `«` and `»`, bytes `$AB` and `$BB`), so software that insists
  on running after `SetPatch` — MMULib's `mmu.library` checks for exactly
  this — finds it. It is an ordinary free semaphore with no data.
- `FindResident` walks `ExecBase.ResModules` (chained arrays included).
  That array is empty, since there is no ROM, so it answers "not found".
- I/O requests: `OpenDevice`/`CloseDevice`/`DoIO`/`SendIO`/`WaitIO`/
  `CheckIO`/`AbortIO`, `CreateIORequest`/`DeleteIORequest`, following
  exec's own rules. `DoIO` sets `IOF_QUICK` and a request the device
  finishes at once posts no message; `SendIO` clears `io_Flags`, so its
  request is always replied to `mn_ReplyPort` (signalling the port, or
  causing a `PA_SOFTINT` port's interrupt), even when it finished at
  once. `CheckIO` reports a request done when `IOF_QUICK` is still set or
  it has been replied, `WaitIO` takes the reply off the port, and
  `AbortIO` of a request that has already completed does nothing. Every
  device volamos provides also has the six standard device vectors
  (`Open`, `Close`, `Expunge`, the reserved one, `BeginIO` at -30 and
  `AbortIO` at -36), so amiga.lib's `BeginIO()`, which jumps through
  `io_Device`, works and leaves `io_Flags` as you set them. A `DoIO`,
  `SendIO`, `WaitIO` or `AbortIO` on a request whose `io_Device` is not
  an open device (it never opened, its `OpenDevice` failed, or it was
  closed) stops the run with an error naming the call. `OpenDevice`
  leaves the request marked replied, so `CheckIO` on one that was never
  sent says it is done, and sets `io_Device` to `NULL` if it fails;
  `CloseDevice` sets `io_Device` and `io_Unit` to -1.
- Disk-based devices: `OpenDevice` of a name volamos does not provide
  loads `DEVS:<name>` (a name with a `:` or `/` in it is taken as the
  path), runs its init routine, puts it on `ExecBase.DeviceList` and calls
  its `Open` with exec's registers (`D0` unit, `A1` request, `D1` flags).
  The answer is the request's `io_Error`, and a failed `Open` leaves
  `io_Device` `NULL`; the device stays loaded. A second `OpenDevice` calls
  `Open` again without loading. `CloseDevice` runs the device's `Close`, and
  a segList it returns (the last opener has gone) unlinks the device and
  unloads it, so the next open loads it afresh. `AddDevice` and `RemDevice`
  work for a device that adds itself. A file that is not a device, or is not
  there, is `IOERR_OPENFAIL`. I/O to a loaded device is the device's own
  code: `DoIO` and `SendIO` set `io_Flags` as exec does and call its
  `BeginIO` vector on the caller's own stack, `AbortIO` calls its `AbortIO`
  vector, and `WaitIO`/`CheckIO` read the request as for any other
  device. A `DoIO` the device does not complete at once blocks the task
  until the device replies it (from another task, a software interrupt,
  anywhere), as on real exec.
- `ColdReboot`: ends the whole run with status 0, as a reset would, and says so
  on stderr (see [Exit codes](CLI-Reference.md#exit-codes)).
- `Alert`, `RawDoFmt` (a field width or precision is capped at 4096; a `NULL`
  `PutChProc`, V45.1's default `stuffChar`, stores the text and its `NUL` at
  `PutChData`).
- `SetFunction` (`A1` = library, `A0.W` = the function's offset, `D0` = the
  new function, as in the NDK) — patches a single library jump-table
  entry with a real `JMP` to guest code and returns a function pointer standing in for
  whatever was there before (a synthesized stub for a host-handled
  entry, the real previous target if already patched), so a guest hook
  can chain through to the original behavior exactly like real
  `SetFunction` callers do. Doesn't support patching an auto-created
  fake (vamos-escape-hatch) library's jump table, since those don't
  have the real 6-byte-per-vector spacing a `JMP abs.l` needs. A patch
  is purely in-memory for the single guest run that installed it —
  there's no persistence across separate `volamos` invocations and no
  shared system-wide library state, so this is only useful for testing
  a program's own hooking logic against itself, not for anything
  resembling a real system-wide patch tool (`Enforcer`, `SnoopDos`) —
  see the "Deliberately out of scope" note below on why.
- Building libraries at runtime: `MakeLibrary` (including its `init`
  routine), `MakeFunctions`, `InitStruct`, `AddLibrary`, `SumLibrary`
  and `RemLibrary`. A library added this way (or by a disk library's
  own init code) is openable by name and its jump table holds real
  `JMP`s. `AddLibrary` sets `LIBF_SUMUSED` and computes `lib_Sum`;
  `SumLibrary` rechecks it (a mismatch is a recovery Alert on
  `stderr`) and `SetFunction` keeps it current. `RemLibrary` runs the
  library's Expunge vector and only acts on libraries loaded from disk
  or added with `AddLibrary` (built-in libraries have no Expunge, so it
  is a no-op for them).
- Software interrupts: `Cause` runs the node's handler for real
  (priority-ordered across exec's five levels, `NT_SOFTINT` guard
  against double-queuing, out-of-range `ln_Pri` rejected, nested `Cause` from a handler queued and run
  afterwards) before returning, under `Forbid` too; inside `Disable` it
  waits for the outermost `Enable`, as on Kickstart 3.1. A message put
  or replied to a `PA_SOFTINT` port, by the program or by volamos (a
  timer request completing), runs the port's interrupt the same way
  before the call returns. `SetIntVector`/`AddIntServer`/`RemIntServer` are
  deliberate loud stubs for every `INTB_*` except `INTB_VERTB`: the
  run stops with a message naming the one requested, since this
  runtime never delivers hardware interrupts. `INTB_VERTB` is the one
  exception — `AddIntServer`/`RemIntServer` accept it (tracked, but
  still never fired; there's no VBlank tick model), since some
  runtime libraries (`ixemul.library`) add one unconditionally on
  every `OpenLibrary` and would otherwise fail to open at all.
- Resources: `AddResource`/`RemResource`/`OpenResource` over a real
  `ExecBase.ResourceList`. No built-in resources (`misc.resource`,
  `cia.resource`, ...) are modelled; `OpenResource` of one returns
  `NULL`.
- Memory regions: guest RAM is a set of regions at the addresses a real
  Amiga has them, chosen by `--cpu` and resizable with `--chip`/`--fast`/
  `--slow`/`--accel`/`--z3` (see the
  [memory map](CLI-Reference.md#guest-memory-map)); addresses outside
  every region are unmapped (reads give 0, writes are dropped).
  `AllocMem`/`AllocVec`/`AllocPooled` honour the memory-kind flags the
  way real exec does: a block is only taken from a region whose
  attributes include *every* requested bit, highest priority first. So
  `MEMF_CHIP` comes from chip RAM, `MEMF_FAST` from fast RAM,
  `MEMF_24BITDMA` skips RAM above the 24-bit space, no flags
  (`MEMF_ANY`) prefers fast RAM and falls back to chip, and
  `MEMF_CHIP|MEMF_FAST` (no such memory) or `MEMF_FAST` on a machine
  with no fast RAM returns `NULL`. `TypeOfMem` reports the owning
  region's real `mh_Attributes` word, and `0` outside RAM and below the
  region's `mh_Lower` (the chip header starts at `$420`, the others past a small
  prologue, as the real one answers `0` for the low memory the system owns):

  | Region | Priority | `TypeOfMem` |
  |---|---|---|
  | chip | -10 | `0x703` |
  | slow | -5 | `0x705` |
  | Zorro II fast | 0 | `0x605` |
  | CPU-board RAM | 30 | `0x505` (`0x705` below 16 MiB) |
  | Zorro III | 0 | `0x405` (assumed, not hardware-checked) |

  `AvailMem` counts only the requested kind (`MEMF_CHIP`, `MEMF_FAST`,
  plus `MEMF_LARGEST`), and `MEMF_TOTAL` reports the whole region size
  rather than the free part. The priorities and attribute words were
  measured on real Kickstart 3.1 (chip, slow, Zorro II and motherboard
  RAM).

  `ExecBase.MemList` holds one real `MemHeader` per region, highest
  priority first — the names (`"chip memory"`, `"memory"`,
  `"expansion memory"`), priorities, `mh_Attributes`, `mh_Lower`/
  `mh_Upper`, and `mh_Free` — with the `mh_First` chain of `MemChunk`s
  describing each region's free blocks (written into the free memory
  itself, as exec does). So a program that enumerates memory sees the
  RAM, and `ExecBase.MaxLocMem` is the chip size. The chain is brought
  up to date when the program calls `Forbid()` or `Disable()` — the
  idiom for walking the list — not on every allocation, so a guest that
  walks it without either may see a slightly stale free count. Free
  blocks smaller than a chunk (8 bytes) are left out of the chain and
  `mh_Free`. `AddMemList`, adding or removing headers, and `AllocAbs`
  are not modelled.
- CPU-detection plumbing: `AttnFlags` (a real, guest-readable
  `ExecBase` field, not a call), `CacheControl`, `Supervisor` (enters
  the routine through a real exception frame — a 68010+ format-0
  vector word included — so it may make further library calls and
  `RTE` anywhere, not just back to the caller).

## utility.library

- Tag-list handling: `FindTagItem`/`GetTagData`/`NextTagItem`/
  `AllocateTagItems`/`FreeTagItems`/`PackBoolTags`. Not there yet:
  `FilterTagChanges`, `FilterTagItems`, `ApplyTagChanges`, `MapTags`,
  `CloneTagItems`, `RefreshTagItemClones`, `TagInArray`, `PackStructureTags`,
  `UnpackStructureTags`, the named-object calls, `GetUniqueID`,
  `Strlcpy`/`Strlcat`, `VSNPrintf` and `SetMem`: a program that calls one stops with
  "unhandled library call: utility.library/NAME ... is not implemented".
- `CallHookPkt`: the hook runs as guest code and can make library calls.
- `Stricmp`/`Strnicmp`/`ToUpper`/`ToLower`.
- 32-bit math helpers: `SMult32`/`UMult32`/`SDivMod32`/`UDivMod32`, and
  the 64-bit products `SMult64`/`UMult64`, which return the exact
  product with the low longword in `D0` and the high one in `D1`, as
  the Kickstart 3.1 library does on a 68020 or later. That ROM swaps
  the halves on a 68000/68010 (and negates a negative `SMult64` result
  inexactly there); volamos gives the 68020 answer on every `--cpu`,
  since that is what programs expect — Workbench 3.1.4's `C:Info`
  shows a wrong disk size otherwise.
- Amiga date conversions: `Amiga2Date`/`Date2Amiga`/`CheckDate`.

## locale.library

Character classification (`IsAlpha`/`IsDigit`/`IsAlNum`/`IsCntrl`/
`IsGraph`/`IsLower`/`IsPrint`/`IsPunct`/`IsSpace`/`IsUpper`/
`IsXDigit`), case conversion (`ConvToUpper`/`ConvToLower`), a
locale-aware `StrnCmp`, and a minimal `OpenLocale`/`CloseLocale`. Every
function uses the classic built-in Amiga charset (Latin-1/ISO-8859-1)
regardless of what `Locale*` is passed in — this is **not** a real
multi-locale/catalog system (no `LC:`-directory scanning, no
translated catalogs), matching `vamos`'s own scope for this library.

`OpenLocale` returns a fully populated `struct Locale` holding the
built-in default locale — the United States one, exactly what a real
`locale.library` returns with no `ENV:Sys/locale.prefs` (values taken
from real Kickstart 3.1 hardware): `"."` decimal point, `","`
grouping, `$`/`USD` currency, US date and time formats, and so on.
Programs built with libnix therefore get a working `setlocale(LC_ALL,
"")`, so `strtod`/`sscanf("%lf")` parse `1.5` correctly.
`loc_GMTOffset` follows the host's time zone (minutes *west* of UTC, so
`-540` in Tokyo and `300` in New York in winter, `240` under daylight
saving), matching the host-local clock `DateStamp` reports. A guest's
`time()` therefore equals the host's, and setting `TZ` on the host runs
a program under another zone.

## intuition.library

Headless: real, inspectable `Screen`/`Window`/`RastPort` structures,
but no actual rendering or user input. `OpenWindow`/`CloseWindow`
attach a window to a single, lazily-created default public screen
(always `WBENCHSCREEN`-typed); `LockPubScreen`/`UnlockPubScreen`/
`GetScreenData` work against it; custom screens aren't supported.
`GetScreenData` takes its size from the low word of `D0` and copies at
most 346 bytes (`sizeof(struct Screen)`), as a real Kickstart 3.1 and 3.2
do: a program that sets the size with `move.w` and leaves garbage above it
gets the bytes it asked for, not the whole struct on top of its stack.
`DisplayAlert` follows real `exec.library` alert semantics, and
`CurrentTime` reads the host clock. `AutoRequest`/`EasyRequestArgs`
(which report which button a real user pressed) return a fixed
default (`TRUE`/`0` respectively) rather than trying to guess, since
there's no display to show anything on in the first place.

`GetPrefs` gives the 232-byte `Preferences` a freshly booted Kickstart 3.1 and
3.2 have (the same on both, read back in Copperline), `min(size, 232)` of them
with the size from the low word of `D0`, and returns the buffer; nothing sets
`Preferences` here, so a program that changes them with `SetPrefs` isn't
supported. `CloseWorkBench` is `TRUE` when it closes the Workbench screen and
`FALSE` if it is already closed or a window is open on it; `OpenWorkBench`
opens it again and returns the screen, as does an `OpenWindow` on the
default screen. The Workbench starts open, as on a booted system (a boot from
ROM alone starts with it closed), and nothing is drawn: closing it changes
only what these calls answer.

`AllocRemember` and `FreeRemember` work as the NDK autodoc describes: each
`AllocRemember` is an `AllocMem` plus a 12-byte `struct Remember` node linked
at the head of the list the key points to (a failed allocation returns `NULL`
and leaves the list alone), and `FreeRemember` frees the nodes, and with
`ReallyForget` the blocks too, and leaves the key `NULL`.

## graphics.library

Headless, like `intuition.library` above: the calls a text-mode program makes,
with nothing drawn. `OpenFont`/`CloseFont`/`SetFont` know the one font
`topaz.font` at 8 (a real `TextFont` with its real metrics, and no glyph
data); `SetAPen`, `SetBPen`, `SetDrMd`, `Move`, `Draw`, `Text`, `TextLength`,
`RectFill` and `SetRast` keep a `RastPort`'s state and draw nothing; `WaitTOF`
and `WaitBlit` return at once. The default screen has a `ColorMap` of the 32
colours the Workbench's has on Kickstart 3.1 and 3.2, which `LoadRGB4` sets
entries of (the one case measured on a real Kickstart is a count within the
map, which volamos does as it does; a count past the map's end stops at it
here, and a `NULL` `ViewPort` or a missing map is ignored) and `GetRGB4`
reads (`-1` past the end, as on a real one). `VBeamPos` gives a scan line, 0 to 312,
where the beam would be: from the emulated time under `--clock-mhz`, so a run
is repeatable, and from the host's clock without; door games seed their
random numbers with it. Every other `graphics.library` call is unhandled.

## Math libraries

`mathffp`, `mathtrans`, `mathieeedoubbas`, `mathieeedoubtrans` — real
FFP/IEEE-754 arithmetic, not fake traps. Includes a faithful
reproduction of a genuine historical AmigaOS quirk: `mathffp.library`'s
`SPSub`/`SPDiv` compute their result with arguments effectively
reversed from what their names suggest (`SPSub(left, right)` actually
returns `right - left`) — this matches real `mathffp.library`, not a
bug in volamos.

## bsdsocket.library

Off unless asked for: [`--net`](CLI-Reference.md#-nethostloopback) gives
the guest `bsdsocket.library`, and without it `OpenLibrary` fails, as on a
system with no TCP/IP stack running. Its sockets are the host's TCP and UDP
sockets, IPv4 only, so there is no stack of volamos's own: a guest reaches
the host's network, or with `--net=loopback` only its loopback interface.
The vectors are the AmiTCP/Roadshow ones, and the newer calls behave as
[AmiNetXDuo](https://github.com/tinic/AmiNetXDuo)'s do (its text parsers,
error codes and messages).

- Sockets: `socket`, `bind`, `listen`, `accept`, `connect`, `send`, `recv`,
  `sendto`, `recvfrom`, `sendmsg`, `recvmsg`, `shutdown`, `CloseSocket`,
  `Dup2Socket`, `getsockname`, `getpeername`, `getdtablesize`. Sockets block
  unless `IoctlSocket(FIONBIO)` says otherwise; `IoctlSocket` also takes
  `FIONREAD`.
- Options: `setsockopt` takes `SO_REUSEADDR`, `SO_KEEPALIVE`, `SO_SNDBUF`,
  `SO_RCVBUF`, `SO_LINGER`, `SO_RCVTIMEO`, `SO_SNDTIMEO` and `TCP_NODELAY`;
  `getsockopt` those and `SO_ERROR` and `SO_TYPE`. Any other option fails
  with `EOPNOTSUPP`. `SO_EVENTMASK` arms `FD_*` events that
  `GetSocketEvents` drains (`FD_CONNECT` is not detected); `SetSocketSignals`
  sets the break and event signal masks, and accepts the urgent-data mask
  without acting on it, as no out-of-band data is detected.
- Descriptors are numbered from 0, as the stack's descriptor table is
  (the first socket a program opens is 0, the next 1, and a closed number is
  reused), so a program that passes `nfds` 1 for its one socket sees it.
- Waiting: `WaitSelect`, on `poll(2)` (Unix hosts only). It replaces the sets
  it is given with the descriptors that are ready, and when a signal in the
  mask it was given ends the wait with no socket ready it returns 0 and leaves
  the sets empty. While it waits, the other tasks run: the task is parked, and
  looks at its sockets again every 10 ms, at once when a signal in its mask
  arrives, or sooner when nothing else can run (a lone task waits on the
  sockets themselves). A service task idle in `WaitSelect` therefore does not
  keep the task whose request it is waiting for from running, as it once did.
- Errors and state: `Errno`, `SetErrnoPtr`, `vsyslog`, and `SocketBaseTagList`,
  which reads the tags it knows by value (`SBTM_GETVAL`) as well as by
  reference. The `SBTC_HAVE_*` tags, which a program asks before calling an
  extension, say `1` for `SBTC_HAVE_LOCAL_DATABASE_API`,
  `SBTC_HAVE_GETHOSTADDR_R_API`, `SBTC_HAVE_ADDRESS_CONVERSION_API` and
  `SBTC_HAVE_INTERFACE_API`, and `0` for the others: the DNS API is not
  implemented.
- Addresses: `inet_addr`, `inet_aton` and `inet_network` take the 4.3BSD
  forms (`0x7f.1`, `0177.0.0.1`, `10.1.2`); `inet_network` reads each part as
  a byte of the network number, so `192.168.1` is `0x00C0A801`. `inet_pton`
  takes only a dotted quad with no leading zeros, and `inet_pton` and
  `inet_ntop` convert IPv6 addresses too (`AF_INET6` as 28 or 23). Also
  `Inet_NtoA`, `Inet_LnaOf`, `Inet_NetOf`, `Inet_MakeAddr`.
  `In_LocalAddr` says whether an address is on a network the guest's
  interfaces are attached to, as 4.4BSD's `in_localaddr()` does: the host's
  interfaces (read with `getifaddrs`) with `--net`, and with `--net=loopback`
  only `127.0.0.0/8`, which is always local (on a Windows host, where the
  host's interfaces are not modelled, it is only that). `In_CanForward` is 0 for the
  `0.x.x.x` and loopback networks and for multicast and reserved addresses.
- Lookups: `gethostbyname`, `gethostbyaddr`, `gethostname`, `gethostid`,
  `getservbyname`, `getservbyport`, `getprotobyname`, `getprotobynumber`,
  `getaddrinfo`, `freeaddrinfo`, `gai_strerror`, `getnameinfo`. Names resolve
  through the host's resolver, or with `--net=loopback` from a host table of
  `localhost` and `loopback` only. `getaddrinfo` and `getnameinfo` answer IPv4
  addresses only, and `getaddrinfo` gives one result. A numeric address
  (`127.1`, `0x7f.1`) given to `gethostbyname` is its own answer, without
  asking a resolver.
- `gethostbyname_r` and `gethostbyaddr_r` do the same lookups into a
  `struct hostent` and a buffer the caller supplies, with the `h_errno` code
  in the `*he` they are given, so tasks don't share one result. The buffer
  holds the address list, an empty alias list, the addresses and the name,
  after up to three bytes to align it; one that is too small, or a `NULL`
  `hostent` or buffer, makes the call fail with `*he` `-1` and `Errno()`
  `ERANGE` or `EFAULT`. The library's own `h_errno` is left alone.
- `getservent`, `getprotoent`, `setservent`, `setprotoent`, `endservent`
  and `endprotoent` step through the host's `services` and `protocols`
  files (`/etc` on Unix hosts), one entry a line as the files have them,
  aliases included. `setservent`/`setprotoent` rewind; `endservent`/
  `endprotoent` close the database, so that the next call reads the file
  again. A line with no name or no `port/proto` is skipped, and a file that
  can't be read is an empty database. `getnetent` returns `NULL`, as there
  is no network database, and `setnetent`/`endnetent` do nothing.
- Interfaces: `ObtainInterfaceList`, `ReleaseInterfaceList` and
  `QueryInterfaceTagList`, which the autodoc ties to
  `SBTC_HAVE_INTERFACE_API`. With `--net` they are the host's interfaces that
  are up and have an IPv4 address (read with `getifaddrs`; the host's loopback,
  `lo` on Linux, is `lo0` to the guest), with the
  hardware address and MTU the host gives them; with `--net=loopback` only
  `lo0` exists, which the list does not name (as in AmiNetXDuo, where the list
  is of the interfaces added to the stack: it is empty, "no interfaces added
  yet") but a query by name answers. An interface that has several IPv4
  addresses is described by its first, where `In_LocalAddr` knows all of them. `QueryInterfaceTagList` answers
  `IFQ_Address`, `IFQ_NetMask`, `IFQ_BroadcastAddress`,
  `IFQ_DestinationAddress`, `IFQ_MTU`, `IFQ_HardwareMTU`, `IFQ_State`,
  `IFQ_AddressBindType` (`lo0`'s is static; the host does not say for its
  interfaces), `IFQ_Metric`, the two DNS address tags (none known),
  `IFQ_GetDebugMode` and, for an interface that has one,
  `IFQ_HardwareAddress`, `IFQ_HardwareAddressSize` and `IFQ_HardwareType`
  (Ethernet). Every other tag (the SANA-II device behind an interface, its
  speed and packet counters) leaves its storage as it was, as the autodoc says
  a value that is not available does. A name that is `NULL` or over 15
  characters is `EINVAL`, one that is no interface `ENXIO`. macOS keeps a Wi-Fi
  interface's real hardware address from programs that are not privileged and
  gives `02:00:00:00:00:00` in its place, which is no address. When the host
  gives none (that, or a tunnel), volamos makes one up: locally administered
  (`02:...`), the same on every run for the same host and interface name, and
  different between interfaces and hosts. `lo0` has none. The calls that change
  interfaces (`AddInterfaceTagList`, `ConfigureInterfaceTagList`,
  `RemoveInterface`) are not implemented.
- `getnetbyname` and `getnetbyaddr` return `NULL`. `ObtainSocket`,
  `ReleaseSocket` and `ReleaseCopyOfSocket` fail with `EOPNOTSUPP`.

Every other vector is an unknown call, as for any library. That includes
the interface-changing, route and Roadshow data calls, and the packet-level
`bpf_*` and `mbuf_*` ones; [#604](https://github.com/sidick/volamos/issues/604)
lists what is missing.

## timer.device

Real time-arithmetic (`AddTime`/`SubTime`/`CmpTime`/`ReadEClock`/
`GetSysTime`) via the documented `io_Device`-as-library-base idiom
real AmigaOS code uses to call these functions. `dos.library`'s
`DOSBase->dl_TimeReq` is a real `timerequest` with its `io_Device`
pointing here too, for callers (e.g. libnix's `clock()`) that read it
directly instead of going through `OpenDevice`. Without `--clock-mhz`,
`GetSysTime`/`ReadEClock` (and Intuition's `CurrentTime`) resolve real
host microseconds, not 1/50 s ticks.

`TR_GETSYSTIME` and `TR_SETSYSTIME` complete at once: through `DoIO`
(or `BeginIO` with `IOF_QUICK`) without a message, through `SendIO` (or
`BeginIO` with `io_Flags` 0) replied to the reply port straight away.

`SendIO(TR_ADDREQUEST)` is genuinely asynchronous: it registers the
request and returns immediately rather than blocking, so a timed
`Wait()` can race a condition variable's signal against the timer
exactly like real pthread/newlib `cond_timedwait` code expects.
Completion delivers through the request's own reply-port signal,
either when its real deadline passes (checked at `Wait`/`CheckSignal`)
or — once every task is blocked and nothing else could possibly make
progress first — fired early by actually sleeping out the real
remaining duration first, so a timed wait still measures its real
requested duration rather than resolving instantly.
`WaitIO`, `CheckIO` and `AbortIO` (exec's, or the device's own vector)
all recognize a still-pending request:
`WaitIO` waits for it (suspending only the calling task, as `DoIO` does)
and takes the reply off its port, so `SendIO` + `WaitIO` sleeps for the
request's time and leaves the port empty; `AbortIO` cancels it with
`IOERR_ABORTED` and replies it to its port, signalling the port, so a
`GetMsg`/`Wait` loop sees it. A task blocked in `WaitIO` wakes at once,
with `IOERR_ABORTED`, if another task aborts its request.
A synchronous `DoIO(TR_ADDREQUEST)` suspends only the calling task,
as `Delay()` does: the other tasks run until its time is up, measured
in microseconds, and a request that is due at once (`{0, 0}`) still
gives them a turn. amiga.lib's `BeginIO` of a `TR_ADDREQUEST` is
asynchronous even with `IOF_QUICK` set, as on a real `timer.device`: the
flag is cleared and the request is replied when its time comes.

A `TR_ADDREQUEST` follows its unit, as on a real machine, so the unit
you pass to `OpenDevice` decides what `tr_time` means (a request copied
from the opened one keeps its unit):

| unit | `tr_time` holds |
| --- | --- |
| `UNIT_MICROHZ`, `UNIT_VBLANK` | the time to wait |
| `UNIT_ECLOCK` | E-clock ticks to wait, as an `EClockVal` (`tv_secs` is `ev_hi`, `tv_micro` is `ev_lo`), at 709379 ticks a second |
| `UNIT_WAITUNTIL` | the system time to wait for, on the clock `GetSysTime()` reads |
| `UNIT_WAITECLOCK` | the E-clock counter to wait for, against what `ReadEClock()` reads |

A `UNIT_WAITUNTIL` or `UNIT_WAITECLOCK` time that has already passed
comes back at once. `UNIT_VBLANK` waits exactly the time given, with no
rounding to a vertical blank. A unit above 4 still opens and acts as
`UNIT_MICROHZ`. Under `--clock-mhz`, `ReadEClock()` reads emulated time,
which only advances while the guest runs, but a request still waits out
host time (as `Delay()` does), so a `UNIT_WAITECLOCK` request can come
back before the emulated counter reaches its target.

## scsi.device

Always present, with no units until a [`-D`/`--disk`](CLI-Reference.md#-d-disk-imagerwunitnremovablemountnamepartname)
image gives it some. `OpenDevice("scsi.device", UNIT, ...)` of a unit with
no image fails as it does on a controller with nothing attached
(`TDERR_BadUnitNum`, or `HFERR_NoBoard` for a unit of 100 or more). Every
request completes inside `BeginIO`: the host file read or write is the
whole of the work. The device identifies itself as
`scsi.device 40.10 (volamos disk image)`, so no one mistakes it for a real
driver.

- **Commands:** `CMD_READ`, `CMD_WRITE`, `CMD_UPDATE` (syncs the file),
  `CMD_CLEAR`, `CMD_FLUSH`, `CMD_RESET`, `CMD_STOP`, `CMD_START`,
  `TD_MOTOR`, `TD_SEEK`, `TD_FORMAT`, `TD_REMOVE`, `TD_CHANGENUM`,
  `TD_CHANGESTATE`, `TD_PROTSTATUS`, `TD_ADDCHANGEINT`,
  `TD_REMCHANGEINT`, `TD_GETGEOMETRY`, `TD_EJECT`, the 64-bit `TD_READ64`/`TD_WRITE64`/`TD_SEEK64`/
  `TD_FORMAT64` and `NSCMD_TD_*64` forms, `NSCMD_DEVICEQUERY` (whose list
  is exactly this set) and `HD_SCSICMD`. Everything else, including
  `TD_RAWREAD` and `TD_GETDRIVETYPE`, answers `IOERR_NOCMD`.
- **Removable media** (`,removable`): `TD_EJECT` (`io_Length` 1 ejects, 0
  loads) and `START STOP UNIT` with LOEJ take the media out and put it
  back. Each change adds one to `TD_CHANGENUM`, flips `TD_CHANGESTATE`,
  and causes every interrupt left with `TD_ADDCHANGEINT` or `TD_REMOVE`
  as the call that changed it returns. A `TD_ADDCHANGEINT` request stays
  with the unit, not replied, until `TD_REMCHANGEINT` (with the same
  `Interrupt`) or `AbortIO` (`IOERR_ABORTED`) ends it. With no disk, a
  read, write, format or seek is `TDERR_DiskChanged` and `TEST UNIT READY`
  is NOT READY, MEDIUM NOT PRESENT. A command started with `Execute()`
  or `System()` shares the unit, so `tdeject` run that way ejects the
  parent's disk and the parent's interrupts run as that call returns. The
  last `CloseDevice` of a unit drops the interrupts and held requests its
  clients left, since their memory may be gone. A fixed unit refuses
  `START STOP UNIT` with LOEJ (CHECK CONDITION, ILLEGAL REQUEST), as a
  real hard disk does.
- **`CMD_STOP`** holds back reads, writes, formats and seeks until
  `CMD_START` or `CMD_RESET` runs them in order; `CMD_FLUSH` aborts them
  with `IOERR_ABORTED` instead.
- **`ETD_*`** commands work, although real `scsi.device` rejects them: the
  change count starts at 1 and never changes (the media is fixed), so a
  request with an older count fails with `TDERR_DiskChanged`.
- **Errors:** a length that isn't whole sectors is `IOERR_BADLENGTH`; an
  unaligned offset, a range past the end or a 32-bit command that would
  cross 4 GiB is `IOERR_BADADDRESS`, with nothing transferred. A zero
  length succeeds and leaves the buffer alone. A write to a read-only
  image is `TDERR_WriteProt`, checked first. There is no `MaxTransfer`
  limit and no buffer alignment requirement.
- **Geometry:** 512-byte sectors. A disk with a Rigid Disk Block reports
  the cylinders, heads and sectors per track in the RDB, as the guest's
  partitioning tools wrote them (when they describe no more blocks than
  the image holds); otherwise an 880 KiB image reports 80 cylinders, 2
  heads and 11 sectors per track, and anything else 16 heads and 63
  sectors. `dg_TotalSectors` is exact up to `0xFFFFFFFF`.
- **`HD_SCSICMD`:** `TEST UNIT READY`, `REQUEST SENSE`, `INQUIRY`,
  `MODE SENSE(6)` (pages 3 and 4), `READ CAPACITY` (10 and 16),
  `READ`/`WRITE` (6, 10 and 16), `SEEK`, `VERIFY`, `SYNCHRONIZE CACHE` and
  a few no-ops. Any other opcode is CHECK CONDITION with ILLEGAL REQUEST,
  and with `SCSIF_AUTOSENSE` the sense data is filled in.

Not yet: mounting an image as a DOS volume with a real filesystem
handler.

## console.device

Only the library unit: `OpenDevice("console.device", -1, ...)`
(`CONU_LIBRARY`) opens without a window and returns the device base in
`io_Device`, as programs such as the Amiga Installer expect, and
`RawKeyConvert` works through it. The window units (`0`, `1`, `3`) still
fail to open with `IOERR_OPENFAIL`: there is no display to put a console
in.

`RawKeyConvert` converts one key event exactly as
[`keymap.library`'s `MapRawKey`](#keymaplibrary) does: on real
Kickstart 3.1 the two give the same bytes for every event tried. A
`NULL` keymap means the default (usa, or whatever `SetKeyMapDefault`
installed); any other is read as a real `struct KeyMap`.

These fail the run with an error naming the call, rather than return
bytes volamos can't vouch for:

- An event chain (`ie_NextEvent` set). `MapRawKey` ignores the chain,
  but real Kickstart 3.1's `RawKeyConvert` handles chains erratically,
  and hangs on some.
- Anything `keymap.library` refuses (see below).
- `CDInputHandler`, which feeds input to console windows, and `DoIO`,
  `SendIO` or `BeginIO` of any command on the unit -1 request.

## keymap.library

`OpenLibrary("keymap.library", ...)` returns a real base (the library
is in ROM on every 3.x Kickstart), and all four of its calls work.
Their behaviour was measured on real Kickstart 3.1 (`keymap.library`
40.4): every raw key under 25 qualifier combinations, every dead key,
and `MapANSI` of every byte.

- `AskKeyMapDefault()` returns the default keymap as a real `struct
  KeyMap` in guest memory, the built-in usa one, which a program can
  read or copy. It stays for the rest of the run.
- `SetKeyMapDefault(keyMap)` makes `keyMap` the one a `NULL` keymap
  means, for `MapRawKey`, `MapANSI` and console.device's
  `RawKeyConvert`.
- `MapRawKey(event, buffer, length, keyMap)` converts one raw key
  event to bytes:
    - Function, cursor and Help keys give their `CSI` sequences.
    - Caps Lock acts as Shift on letters only.
    - A key that doesn't repeat gives nothing with `IEQUALIFIER_REPEAT`.
    - Ctrl gives control codes the way Kickstart does, which isn't
      quite the RKRM's rule: Ctrl+`2` is `$00` and Ctrl+`6` is `$1E`.
    - Dead keys work: Alt+`F`/`G`/`H`/`J`/`K` give nothing themselves,
      and if the event's `ie_Prev1DownCode`/`ie_Prev1DownQual` name one,
      the next key it changes comes out accented in Latin-1, with any
      qualifier.
    - A key-up event, an `ie_Code` of `$78` or above, or an event that
      isn't `IECLASS_RAWKEY` gives 0 bytes. The event chain is not
      followed.
    - If the result won't fit in `length` bytes, it returns -1 and
      writes nothing.
- `MapANSI(string, count, buffer, length, keyMap)` finds the raw
  code/qualifier pairs that type `string`: the longest key string
  first (`$9B A` is cursor up), a dead key and the key it changes for
  an accented letter (`é` is Alt+`F`, then `E`), and otherwise the same
  choice as Kickstart's (`$0D` is the Enter key, `*` the keypad's).
  If the pairs won't fit in `length`, it returns -1, with the pairs of
  the characters before it written.

These fail the run with an error naming the call. The first three
depend on the keymap, and the default one has none of them:

- A key-up event for a key whose type has `KCF_DOWNUP`.
- A key type with both `KCF_STRING` and `KCF_DEAD`.
- `MapANSI` over a keymap with double dead keys (a third-party keymap
  such as the German one). `MapRawKey` handles those, following the
  RKRM.
- `MapANSI` with a negative `count` or `length` (`-1` doesn't mean "up
  to the `NUL`"), or a `string` running past the end of memory.
- `SetKeyMapDefault(NULL)`.

## expansion.library

The Zorro autoconfig bookkeeping library — and here, the truthful
answer that nothing is plugged in. It's in Kickstart on every real
Amiga, including a bare A500 with an empty expansion connector, so
returning `NULL` for it (as volamos did until
[issue #292](https://github.com/sidick/volamos/issues/292)) let a guest
read "no expansion bus" as "broken Kickstart" — the real Workbench
3.1.4 `BindDrivers` took the second reading and exited 20 in silence.

Implemented, and answering for real:

- `FindConfigDev` walks a real `ConfigDev` list, with `-1` wildcards for
  manufacturer and product. It finds nothing, because nothing is
  plugged in — and finds a board a guest added itself with
  `AddConfigDev`, which `RemConfigDev` takes back off.
- `ObtainConfigBinding`/`ReleaseConfigBinding` — no-ops. They exist so
  two driver binders don't claim the same board; with no boards there's
  nothing to serialize. `BindDrivers` calls them.
- `GetCurrentBinding`/`SetCurrentBinding` round-trip the
  `CurrentBinding` struct through `ExpansionBase`'s own private field,
  as on hardware.
- `AllocConfigDev`/`FreeConfigDev` really allocate and free a zeroed
  `ConfigDev`.
- `AllocExpansionMem`/`AllocBoardMem` fail (`0`): there is no
  autoconfig address space to carve a board window out of, and "cannot"
  is the honest answer. `FreeExpansionMem`/`FreeBoardMem` are no-ops.

`ExpansionBase` itself is real — `eb_Flags`, the private
`CurrentBinding`, and well-formed empty board and mount lists at their
documented offsets — so a guest walking `eb_MountList` finds an empty
list rather than garbage.

Deliberately *not* implemented, because each one **acts** and a silent
success would leave a guest believing something false:
`ConfigBoard`/`ConfigChain` (configure a board into the address map),
`ReadExpansionRom`/`ReadExpansionByte`/`WriteExpansionByte` (address a
board's autoconfig space — with no boards there's no address to pass),
and `MakeDosNode`/`AddDosNode`/`AddBootNode` (mount a filesystem;
volumes come from `-V`/`-a` instead). Each fails loudly, naming the
library and LVO.

## volamos.audio: the AHI driver

With [`--audio-wav`](CLI-Reference.md#-audio-wav-file) or [`--audio`](CLI-Reference.md#-audio), volamos has a built-in
**AHI audio driver**, so AHI programs make sound: it is the library
`DEVS:AHI/volamos.audio` that `ahi.device` (the one you supply) or a program
that hosts AHI drivers itself, such as ARI's server, opens with `OpenLibrary()`,
and whose "hardware" is the WAV file or the host's audio device. Without a flag, none of this exists.

- **What it offers.** One mode, `DEVS:AudioModes/VOLAMOS` (audio ID
  `0x00490001`, "volamos:16 bit stereo++"), which volamos provides as a virtual
  file (it appears where `DEVS:` has no such file), and the library, version 4,
  under its name, `AHI/volamos.audio` and `DEVS:AHI/volamos.audio`. It mixes with
  AHI's routines (`AHISF_MIXING`), takes 16-bit stereo or mono (a mono mix plays on both
  channels), and leaves the buffer length to
  the host from the player frequency (`AHISF_TIMING`). Rates 8000, 11025, 16000, 22050,
  32000, 44100 and 48000 Hz. No hi-fi (32-bit), recording, effects, or per-channel
  mixing; `AHIsub_SetVol` and the others the host does itself answer `AHIS_UNKNOWN`.
- **How it plays.** `AHIsub_Start` starts a process of its own that, once per buffer,
  calls the player hook, the pre-timer function (if it says skip, the pass is silent),
  the mixer hook and the post-timer function, as AHI's driver documentation says, and
  writes the buffer to the file. It runs under `Forbid()` while it mixes, at priority 60.
  `AHIsub_Stop` ends it within one buffer. One allocation at a time: a second
  `AHIsub_AllocAudio` gets `AHISF_ERROR` until the first is freed.
- **Time.** Passes are paced by the run's clock: the host's normally, emulated time
  under `--clock-mhz` (the same file every run). See [`--clock-mhz`](CLI-Reference.md#-clock-mhz-n).
- **Where it plays.** A WAV file ([`--audio-wav`](CLI-Reference.md#-audio-wav-file)), a directory
  of stem files ([`--audio-stems`](CLI-Reference.md#-audio-stems-dir)), the host's
  audio device ([`--audio`](CLI-Reference.md#-audio), a build with the `host-audio` feature), or any of them together.
- **An AHI program.** `ahi.device` itself loads from `DEVS:` (see
  [exec.library](#execlibrary)), so a program that plays through it works with
  this driver behind it: ARI's `ahi.device` plays into `--audio-wav` or
  `--audio` that way. The stock
  `ahi.device` 4.18 works too, with a real `iffparse.library` (it parses its mode files
  with it) in `LIBS:`: volamos has no `iffparse.library` of its own, but loads a disk
  one like any other.

## icon.library

ROM-resident on 3.x — it isn't on a Workbench 3.1.4 install disk at
all — so it always opens. Reading and writing icons both work.

- `GetDiskObject` reads `name.info` and returns a real `DiskObject`,
  with the `FreeList` just after it that `FreeDiskObject` uses. The
  classic `.info` format is read in full: the default tool, tool types,
  tool window, stack size, position, drawer data (including the 2.x
  `dd_Flags`/`dd_ViewModes`) and the icon's images. OS 3.5 ColorIcons,
  PNG icons and NewIcons read like any other, from their classic part:
  NewIcons' image data is stored in extra tool types, and a ColorIcon's
  or PNG icon's extra picture data is ignored, so the answers a program
  gets are the tool types and settings, not pixels.
- A name with no `name.info` returns `NULL`, with `IoErr()` set to why
  (`ERROR_OBJECT_NOT_FOUND` for a plain missing icon) — the routine
  "does this file have an icon?" question. A file that isn't an icon
  (junk, empty, cut short) gives `NULL` with `IoErr()` `0`, as a real
  3.1 does; a directory named `name.info` gives
  `ERROR_OBJECT_WRONG_TYPE`. A volume's icon is `SYS:.info`: the name
  plus `.info`, with no special `Disk` name.
- `GetDiskObject(NULL)` allocates an all-zero `DiskObject` (magic and
  version included), as a real 3.1 does.
- `GetDefDiskObject` reads `ENV:Sys/def_<type>.info`, and when that file
  is missing returns a built-in default icon of the type, as a real 3.1
  does. It has the real icon's gadget size and flags, a drawer's
  window (`50,50 400x100`) and a disk's default tool
  `SYS:System/DiskCopy`; the pictures are blank planes of the right
  size, because the artwork is Commodore's. `WBDEVICE` gives `NULL`
  with `ERROR_OBJECT_NOT_FOUND`, and `WBAPPICON` or any other type
  gives `NULL` with `IoErr()` untouched.
- `GetDiskObjectNew` falls back to the default for the object's type
  when there is no icon file: a volume root is a disk, any other
  directory a drawer, and a file a tool — unless its execute bit is
  denied (`Protect -e`, kept in the file's [`.uaem`](Volumes-and-Assigns.md)
  sidecar), when it is a project. A plain file with no protection bits
  is therefore a *tool*, whatever it holds; that is what a real 3.1
  does.
- `FreeDiskObject`, `FreeFreeList` and `AddFreeList` work on the
  `FreeList` of such an object. `NULL` is ignored. Passing a pointer
  that didn't come from `GetDiskObject` fails the run, naming the call.
- `PutDiskObject(name, diskobj)` writes `name.info` (`SYS:.info` for a
  volume) from the guest `DiskObject`,
  replacing any file there: the default tool, tool types, tool window,
  stack, position, drawer data and images, so what `GetDiskObject` read
  is what gets written back. The directory must exist (`FALSE` with
  `IoErr()` otherwise). Workbench isn't notified, as there is none. A
  `DiskObject` pointer that doesn't lead to readable memory fails the
  run, naming the call, rather than writing garbage to the file.
  The file is replaced atomically. Only the classic part is written:
  reading an OS 3.5 ColorIcon or PNG icon and putting it back drops its
  extra picture data, leaving the classic icon.
- `PutDefDiskObject` writes `ENV:Sys/def_<type>.info` for the object's
  `do_Type` (creating `ENV:Sys` if needed), which `GetDefDiskObject`
  then reads back. It doesn't write `ENVARC:`. `WBDEVICE` and other
  types with no default give `ERROR_BAD_NUMBER`.
- `DeleteDiskObject` deletes `name.info` exactly as `DeleteFile` would.
- `FindToolType`, `MatchToolValue` and `BumpRevision` are implemented in
  full: case-insensitive tool-type lookup (a bare flag entry like
  `DONOTWAIT` is found), `|`-separated value matching, and
  `Copy_of_`/`Copy_<n>_of_` renaming truncated to 30 characters. Note
  the capital `C`: the autodoc's examples show `copy_`, but both the
  3.1 and 3.2 libraries write `Copy_`, and match the old name without
  regard to case.
  `BumpRevisionLength` (3.1.4 and later) takes a limit of its own, so
  copies of long file names can be named, and follows 3.2's
  `icon.library`: a limit of 9 gives `Copy_of_f`, and it returns `NULL`
  when the limit is too small (8 or less, or 19 or less when the copy
  is numbered). The buffer must hold the limit plus the NUL.

The 3.5+ calls (`GetIconTagList`, `PutIconTagList` and friends) aren't
part of the 3.1 interface and fail the run loudly, naming the call.
Nothing here draws an icon: the images are kept as data only.

## battclock.resource

The battery-backed clock chip, backed by the host clock — the one
system *resource* on `ExecBase`'s resource list from startup, so
`OpenResource("battclock.resource")` returns a real base:

- `ReadBattClock()` — seconds since 1978-01-01, the same host clock
  (and the same epoch) `DateStamp`/`GetSysTime` report, so an unwritten
  chip reads the same time as the system clock, and a `SetClock SAVE` /
  `SetClock LOAD` round trip doesn't shift the time. In the host's
  *local* time, as an Amiga clock reads — see
  [Differences from vamos](Differences-from-vamos.md), which reports
  UTC.
- `WriteBattClock(secs)` — sets the chip, which then keeps ticking from
  there for the rest of the run. Like `SetClock SAVE` on real AmigaOS,
  it doesn't change the system time, and nothing persists past the
  invocation (volamos is one process per run, with no boot state). Note
  that the reverse direction isn't available either: `timer.device`'s
  `TR_SETSYSTIME` is a no-op here (there's no virtual clock to set), so
  `SetClock LOAD` can't push a written chip value back into the system
  clock — after writing the chip to some distant time, `ReadBattClock`
  and `DateStamp` will disagree for the rest of the run.
- `ResetBattClock()` — puts the chip back to 1978-01-01, per the NDK
  autodoc.

Other resources (`misc.resource`, `ciaa.resource`/`ciab.resource`,
`disk.resource`, ...) are absent, so `OpenResource` returns `NULL` for
them. The CIA resources in particular would mean emulating the CIA
timers and interrupt wiring — see "Deliberately out of scope" below. A
guest can still `AddResource` a resource of its own and find it again
with `OpenResource`; `--snoop` logs every resource open alongside the
library and file opens.

Why this one matters in practice: the m68k-amigaos-gcc startup code
opens every library *and resource* on `__LIB_LIST__` before `main()`,
and the stock crt0 doesn't check the result — so a program that merely
references `BattClockBase` used to jump through `NULL` and die before
reaching `main`.

## Deliberately out of scope

- **Real windowing/GUI** — no `Screen`/`Window`/`Gadget` model, no
  display at all. volamos targets command-line tools, not Workbench
  applications or games.
- **Custom-chip access** (graphics, audio, disk hardware) — nothing to
  emulate here for a console tool.
- **Cross-process IPC/message-port bridging** — volamos runs one guest
  process at a time (`System()`/`Execute()`/`RunCommand` run a nested
  program to completion synchronously, not concurrently).
