# volamos — Project Plan (Phase 1 complete; Phase 2 breakdown)

This document records the repo-preparation plan and Phase 1 task breakdown
agreed for volamos, a Rust-native successor to `vamos` (see the original
proposal for full background, architecture, non-goals, and later-phase
scope), plus — now that Phase 1 is implemented — verification notes on
what was actually built, the Phase 2 task breakdown, the fd/SFD metadata
decision, and phase-level summaries for Phases 3-6. Sections A/B below
are the original plan, kept for the record; "Phase 1 as built" corrects
the details that ended up differing.

## Decisions made

- **License**: `MIT OR Apache-2.0` dual license (standard Rust convention).
  `LICENSE-MIT` + `LICENSE-APACHE` at repo root, `license = "MIT OR
  Apache-2.0"` in Cargo.toml.
- **CI**: GitHub Actions, hosted runners (`ubuntu-latest`, `macos-latest`).
  No self-hosted infra.
- **Phase 1 test fixture**: hand-authored 68k assembly program, assembled
  with vasm where available. Both the `.s` source and the built binary are
  committed under `fixtures/`, with a README explaining how to regenerate
  it. Not a CI-time build dependency.
- **Rust edition**: current stable edition (2021, or 2024 if toolchain
  support is confirmed unproblematic) — not a hard blocker either way.
- **CPU speed: fastest possible, no throttling** (decided 2026-08-18).
  `Runtime::run` steps the CPU as fast as the host allows; there is no
  cycle-timing/pacing code anywhere in the runtime (the `m68k` crate
  does carry per-instruction cycle-count tables internally, ported from
  Musashi for its own correctness/JIT purposes, but volamos doesn't use
  them for wall-clock throttling). This is deliberate, not an oversight
  — it matches the project's core value proposition ("same as vamos,
  but faster"), and unlike a full-system emulator there's no hardware
  (CIA timers, Copper, audio) that emulated time needs to stay in sync
  with. Known edge case, not a blocker: software with a busy-wait delay
  loop calibrated to real 68000 speed (7.09/7.16 MHz) will see that
  loop finish near-instantly rather than after a real delay — harmless
  for the CLI-tool target audience (compilers/assemblers/linkers), but
  worth remembering if a corpus binary ever behaves oddly around
  timing. If that happens, the fix is a **per-invocation, opt-in** knob
  (e.g. a `--speed`/cycles-per-second CLI flag using the crate's
  existing cycle-count data to pace execution for just that run) —
  not a global default, since fastest-possible should stay the
  default for everything else.

## A. Repo setup

1. Cargo workspace with two crates:
   - `crates/volamos-core` (lib) — CPU wrapper, memory/address space, hunk
     loader, trap dispatch, library-stub registry.
   - `crates/volamos` (bin) — CLI entry point, depends on core.
2. Dependencies: the `m68k` crate (pinned, behind a thin internal `Cpu`
   trait so an `r68k` fallback is a swap, not a rewrite), `anyhow`/
   `thiserror`, `clap`, `log`/`env_logger` or `tracing`. Nothing else in
   Phase 1.
3. GitHub Actions workflow: matrix `{ubuntu-latest, macos-latest}` × stable
   Rust; `cargo fmt --check`, `cargo clippy -- -D warnings`, `cargo test`.
4. `.gitignore`, `LICENSE-MIT`, `LICENSE-APACHE`, expanded README.
5. `fixtures/` directory with README on how test binaries are produced.

## B. Phase 1 implementation — task breakdown

Dependency order: T1 → (T2, T3 in parallel) → T4, T5 → T6.

- **T1 — Workspace + skeleton + CI.** Includes the `Cpu` trait and a stub
  `AddressSpace` type so T2/T3 can start against stable interfaces.
  Sequential, do first.
- **T2 — CPU integration + memory model** (`volamos-core`): integrate the
  `m68k` crate, implement the memory bus/`AddressSpace` (flat RAM segment +
  reserved low region for fake library jump tables), run a hand-fed
  instruction sequence in a unit test, expose stepping. Explicit
  deliverable: a go/no-go on the `m68k` crate (API shape, trap/
  illegal-instruction hook support, license, maintenance) — fall back to
  `r68k` here if needed. Biggest risk in the project; front-loaded.
- **T3 — Hunk loader + test fixture**: minimal AmigaOS hunk-format loader
  (HUNK_HEADER/CODE/DATA/BSS/RELOC32/END, single-hunk binaries), plus the
  fixture binary itself — a few instructions calling one library function
  (JSR through A6 + negative LVO offset into the fake jump table), then
  exit. Runs parallel to T2; only needs T1's `AddressSpace` interface.
- **T4 — Trap-and-dispatch mechanism** (after T2): the core proof.
  Populate the fake library jump table so each LVO entry triggers a trap;
  on trap, decode PC → (library, offset), call a registered Rust handler,
  write result to D0, RTS back. Exactly one faked call for Phase 1, with
  observable output (e.g. stdout), plus a clean exit path.
- **T5 — CLI entry point** (after T2/T3): `volamos <binary> [args]` — load
  hunk file, set up stack/registers, run loop, propagate 68k exit code as
  process exit code, `-v` logging of trapped calls.
- **T6 — End-to-end smoke test** (after T4/T5): integration test running
  the fixture through the full stack, asserting the faked handler fired
  with expected args, output/exit code are correct, and termination is
  clean. Wired into CI — this is Phase 1's "done" criterion.

## Execution

Repo scaffolding (T1) and Phase 1 implementation (T2–T6) are being carried
out by Sonnet 5 coding-agent workers, orchestrated by a fable-model
coordinator that sequences dependencies, reviews each worker's diff, and
reports final status. No commits are made automatically — changes are left
for review before committing.

## Phase 1 as built — verification notes (2026-08-18)

Phase 1 is complete, committed, and pushed. The sections above are kept
as the historical plan; where the implementation diverged, the code is
authoritative. Verified against the actual repo state:

- **Rust edition**: **2024** (workspace `edition = "2024"`, `resolver =
  "3"`), not 2021. The 2024 toolchain caused no problems.
- **Dependencies**: the *only* external dependency is `m68k = "=0.10.14"`
  (in `volamos-core`). The planned `anyhow`/`thiserror`, `clap`, and
  `log`/`env_logger`/`tracing` were **not** brought in: errors are
  hand-rolled enums (`LoadError`, `DispatchError`, `RuntimeError`) with
  `Display`/`Error` impls, and the CLI's argument parsing is hand-rolled
  in `crates/volamos/src/main.rs`. Keep this bias in Phase 2 — add a
  dependency only when a task genuinely needs it.
- **m68k crate pin**: `=0.10.14` is still the latest release on
  crates.io as of 2026-08-18, so the pre-1.0-churn risk has not
  materialised; the exact pin stands.
- **Module layout** (`crates/volamos-core/src/`): `cpu.rs` (the `Cpu`
  trait, `DataRegister`/`AddressRegister`, `StopReason`/`TrapInfo`/
  `TrapKind`), `backend.rs` (`M68kCpu` wrapping the `m68k` crate's
  `CpuCore`; also home of `TRAP_TABLE_BASE`/`TRAP_TABLE_SIZE`/
  `TRAP_TABLE_END`), `memory.rs` (`AddressSpace` trait + `FlatMemory`),
  `loader.rs` (`parse`/`load`, `HunkFile`/`LoadResult`), `dispatch.rs`
  (`LibraryTable`, `LibraryHandler`, `HandlerContext`, `Runtime`).
- **Trap mechanism actually used**: A-line opcodes. `LibraryTable::
  register` writes `0xA000 | slot` at `base + lvo`; the `m68k` crate
  surfaces A-line words as a `StepResult::AlineTrap` *without* taking
  the hardware exception, `Runtime::run` decodes the slot, calls the
  Rust handler, then performs the RTS itself (pop return address off
  A7, `set_pc`, which also invalidates the backend's prefetch queue).
  The reserved region is `[0x0000, 0x1000)`, prefilled with an
  "unknown call" sentinel opcode; the fake `DOS_LIBRARY_BASE` is
  `0x0800`, `LVO_PUTSTR = -948`. Clean exit is an address-based
  sentinel: `EXIT_STUB_ADDR` (last word of the reserved region) is
  pre-pushed as the outermost return address; a trap at that PC ends
  the run with D0 as the exit code.
- **Phase 1 shortcuts Phase 2 must replace or formalise**: `Runtime::
  new` pre-seeds `A6 = DOS_LIBRARY_BASE` (no `OpenLibrary` exists);
  guest memory is a fixed 1 MiB `FlatMemory` with the stack at the top
  and the program loaded at `TRAP_TABLE_END`; the CLI accepts guest
  `[args...]` but ignores them.
- **Fixture**: `fixtures/hello` is a *two*-hunk executable (CODE +
  DATA, one RELOC32) built from `hello.s` (vasm mot syntax), with
  `fixtures/gen_hello.py` as a toolchain-free byte-identical
  generator. The loader also skips `HUNK_SYMBOL`/`HUNK_DEBUG` — a bit
  broader than the plan's minimum.

None of these divergences is a defect; the plan text above is simply
superseded on those points.

## fd/SFD metadata decision (due start of Phase 2 — decided)

Every call implemented beyond Phase 1's hand-registered `PutStr` needs
per-function metadata: name, LVO offset, and argument-register
assignments. Three candidate sources were on the table; the repo is
`MIT OR Apache-2.0`, which constrains the choice:

- **NDK `.fd` files** — carry Amiga NDK licensing (proprietary,
  Cloanto/Hyperion lineage); not redistributable under MIT/Apache.
  **Rejected.**
- **amitools/vamos tables** — amitools is **GPLv2** (verified against
  the upstream repo on 2026-08-18; the proposal's "BSD-ish" assumption
  was wrong), and its bundled `.fd` files are the Commodore-supplied
  NDK ones anyway. Deriving our tables from them would GPL-encumber an
  MIT/Apache codebase and inherit the NDK provenance. **Rejected.**
- **AROS's `.conf` interface descriptions** — AROS's build generates
  `.sfd`/`.fd` files for its ROM libraries *from* a `.conf` source file
  per library (e.g. `rom/dos/dos.conf`); AROS does not check in core
  `.sfd` files at all (a GitHub code search found only 15 `.sfd` files
  in the whole tree, all in third-party/contrib components — SFD is an
  NDK-3.9-lineage format AROS barely uses). **Chosen as the reference
  source**: the `.conf` file's `##begin functionlist` block is the same
  facts an SFD would encode, under the AROS Public License (an
  MPL-1.1-derived, file-level copyleft license), with one important
  qualifier: we do **not** vendor the `.conf` file into this repo. A
  one-shot codegen tool (`tools/gen_lvos.py`, T7 below) reads it and
  emits our own Rust tables containing *only ABI facts* — function
  name, LVO offset, register list — with a provenance comment. No
  descriptive text, comments, or file structure is copied. The
  generated `.rs` files are checked in (codegen is not a build-time
  dependency), so contributors and CI never need AROS's source at all.
  (Earlier drafts of this document called this source "AROS SFD
  files" — corrected 2026-08-18 after a licensing due-diligence pass;
  see below.)

**Rationale (revised 2026-08-18 after a dedicated due-diligence
pass — see the "Licensing due diligence" subsection below for the full
report).** The original framing was "AROS's license is what makes this
safe." That was imprecise and has been corrected: AROS's `.conf` data
is not independently clean-room-verified against Commodore's ABI — it's
*deliberately identical* to it, because binary compatibility with real
Amiga software requires it. So AROS's permissive license doesn't, by
itself, "launder" the content; if the underlying facts were protectable
expression, AROS's own copy would have the same problem, license or
not. **The actual safety net is that bare ABI facts — a function name,
a signed offset, a short list of register letters — are themselves
very likely uncopyrightable** under both US law (17 U.S.C. §102(b);
*Feist Publications v. Rural Telephone*, 499 U.S. 340 (1991); *Lotus
Development v. Borland*, 49 F.3d 807 (1st Cir. 1995); the merger
doctrine, since there is only one way to express "Open is at LVO -30
taking D1, D2") and EU/UK law (*SAS Institute v. World Programming*,
CJEU C-406/10 (2012): "neither the functionality of a computer program
nor the programming language and the format of data files … constitute
a form of expression" protected by the Software Directive). Note for
the record: *Google v. Oracle*, 593 U.S. 1 (2021) is sometimes cited as
holding APIs uncopyrightable — it did not; the Court assumed
copyrightability arguendo and decided the case on **fair use**, for a
much larger taking (11,500 lines of declaring code) than anything at
stake here. Given that theory, AROS remains the right *source* to use
it against: if the "just facts" position were ever challenged, AROS is
an open, non-litigious counterparty whose worst case is APL compliance
obligations, which is a categorically safer position than the
alternative of extracting from Hyperion/Cloanto's proprietary,
no-stated-license NDK files (see the due-diligence subsection). If the
human disagrees with the "ABI facts" position, the fallback is
hand-typing tables from documentation as calls are needed — slower but
equally clean; see CLARIFYING QUESTIONS.

### Licensing due diligence (2026-08-18)

A dedicated research pass (fable agent, WebSearch/WebFetch, plus direct
inspection of a locally downloaded NDK 3.2 R4 archive from Aminet) was
run specifically to stress-test this decision rather than rubber-stamp
it. Summary of what it found and changed:

- **Verified the actual generator output is facts-only.**
  `tools/gen_lvos.py`'s emitted `.rs` tables were checked directly:
  name/offset/register data only, no argument names, no C types, no
  comments carried over from the source. Flagged risk to guard against:
  the `.conf`/`.fd`/`.sfd` *source* formats do carry comments and typed
  argument names, so a future careless edit to the generator could
  start pulling in expression rather than facts — worth a standing
  warning in the generator (added, see `tools/gen_lvos.py`'s docstring)
  and in code review for any change to it.
- **Examined the official NDK directly.** Downloaded and read NDK 3.2
  R4 (Hyperion Entertainment's own Aminet upload). Finding: there is no
  license at all — no `LICENSE` file, `ReadMe-NDK.txt` is a changelog
  with no legal terms, and neither the `.fd` nor `.sfd` files carry a
  copyright header. The C headers claim Hyperion copyright ("Developed
  under license") but grant no reuse rights. This is *not* better than
  "unknown" (as one open-source Amiga toolchain project's own README
  candidly labels NDK 3.2's license) — it is copyright-default
  all-rights-reserved, from a rightsholder lineage (Hyperion/Cloanto)
  with a real history of Amiga IP litigation. **Conclusion: the NDK's
  own files must never be used as a codegen source for committed
  tables** — see `tools/ndk_verify.py` below for the one sanctioned use
  of a local NDK copy.
- **GPL tool taint check**: running a GPL-licensed conversion tool
  (`fd2sfd`/`sfdc`) over NDK data doesn't change the NDK data's license
  status in either direction — GPL only covers a tool's own code, not
  transformed input data that doesn't embed pieces of the tool itself
  (GNU GPL FAQ, "In what cases is the output of a GPL program covered
  by the GPL?"). Moot for us anyway: `gen_lvos.py` needs no such tool.
- **Ecosystem precedent**: amitools/vamos (GPLv2) ships Commodore/NDK
  `.fd` files verbatim with no license grant found for them; the
  AmigaPorts m68k-amigaos-gcc project's own README calls NDK 3.2
  "unknown license" while distributing it anyway. The community norm is
  "ship it and rely on rightsholder tolerance." An MIT/Apache project
  should not adopt that norm; AROS's `.conf` files, under an open
  license from a cooperative counterparty, remain the better source
  even though the underlying facts are identical either way.

**Verdict: proceed as-is (AROS `.conf` as the generated, committed
source), reframed on uncopyrightability rather than AROS's license per
se, with the official NDK held in reserve strictly as a local,
never-vendored, never-committed verification oracle** — which is
exactly what `tools/ndk_verify.py` (added 2026-08-18) does; see below.
This is due-diligence research, not legal advice, and is US/EU-centric;
Simon's specific distribution jurisdiction hasn't been analyzed.

### `tools/ndk_verify.py` — NDK cross-check tool (not a codegen source)

Simon asked directly: since the facts themselves are uncopyrightable,
could a tool parse the *official* NDK `.fd`/`.sfd` files and keep only
our own derived facts in the repo, the same way `gen_lvos.py` does for
AROS? Mechanically yes — but the practical risk is asymmetric even
under an identical legal theory (see the due-diligence subsection
above): if the "just facts" position were ever challenged, AROS's
worst case is an open-source project's license-compliance ask, while
the NDK's worst case is a claim from a rightsholder with real
litigation history and *no* stated license to fall back on at all. So
the NDK is used for **verification only**, never as an input to any
committed, generated file:

- `tools/ndk_verify.py` takes `--ndk-fd <path>` (a local, personally
  obtained copy of an official NDK `_lib.fd` file, kept **outside**
  this repo — the tool refuses to run against a path inside the repo
  tree as a defense-in-depth check) and `--our-table <path>` (one of
  our committed `lvos/*.rs` files), parses both for the same bare
  facts, and prints a diff: agreements, real disagreements (offset or
  register mismatches — these are the ones worth investigating),
  NDK-only entries (not yet implemented, informational), and
  our-table-only entries (worth understanding — could be a genuine
  AROS extension beyond the real ABI, exactly the KS/WB 3.1-drift risk
  this document already flagged).
- **First real run, against NDK 3.2 R4's `dos_lib.fd`/`exec_lib.fd`**:
  `dos.library` — 154 of 162 committed entries overlap with the NDK
  file and **all 154 agree exactly** (offset and registers) — zero
  disagreements. The 8 entries in our table but not in NDK's file are
  AROS's own private-slot names (`OpenLib`/`CloseLib`/etc. — NDK names
  the *same* slots `dosPrivate1..7`, a naming difference, not a
  functional one) plus a few real AROS-only additions
  (`AssignAddToList`, `DisplayError`, `DosGetString`, `ScanVars`,
  `GetSegListInfo`, `CliInit`) to note as out-of-scope-for-3.1
  candidates if the exec/dos handler implementation ever reaches them.
  `exec.library` — 115 of 153 entries overlap and **all 115 agree**;
  38 of our table's entries (mostly `AVL_*` tree helpers and other
  AROS-internal additions) are confirmed **not** present in the real
  NDK 3.2 API at all — concrete evidence of the AROS-drift risk this
  document already anticipated, and a concrete list to exclude/flag
  when Phase 3 picks which exec.library calls to implement.
- **Bonus finding, not yet acted on**: a handful of NDK `.fd` comments
  record a minimum version in recognizable short phrasings (e.g. "added
  for V39 dos", "unimplemented until dos 36.147") — `ndk_verify.py`
  extracts just the version token from these (never the full sentence)
  and reports them as candidates for a future `since`-version field
  (see the next subsection). This is the seed of a fix for the
  "where does AROS end and 3.1 begin, and where will 3.2+ begin later"
  concern Simon raised — see below.
- Not wired into CI and not a build dependency — it's a manual,
  local, dev-time cross-check, run by hand when there's an official
  NDK copy available to check against.

### Future work: a `since`-version field (not yet implemented)

Simon's concern, restated: an AROS-derived table entry currently has
provenance (*which AROS source it came from*) but no statement of
*which real AmigaOS version it's actually valid for* — which matters
now for staying within the KS/WB 3.1 target, and will matter again
when the project later moves to targeting 3.2+. Proposed fix, not yet
built: add a `since: <version>` field to `LvoEntry`, populated from the
NDK Autodocs' own "available since Vxx" statements (a historical fact
with even less claim to expression than an offset+register list) —
cross-referenced via a tool in the same spirit as `ndk_verify.py`, but
note Autodocs are prose-heavy in a way `.fd` files are not, so that
tool needs the same "extract only the version token, never the
surrounding text" discipline applied even more carefully. Once
present, targeting a given OS version becomes a mechanical filter
(`since <= V40` for 3.1, `since <= V45` for 3.2) rather than a fresh
audit each time the target changes. Deferred rather than built now —
scope it when Phase 3 needs to start making since-version-gated
implementation decisions.

**3.1-compatibility note (added 2026-08-18, after the sourcing decision
above but relevant to it):** AROS's SFDs track AROS's own evolving API,
which is a superset of — and in places diverges past — genuine
Kickstart/Workbench 3.1 (V40). Now that Simon has set KS/WB 3.1 as the
first-stage compatibility target, LVO/register facts pulled from AROS
should be treated as *candidates* to cross-check against 3.1-era
documentation (NDK 3.1 Autodocs, RKRM) where a call's signature might
have changed since V40 — not assumed correct as-is. This doesn't change
the sourcing decision (still AROS SFDs, still facts-only), just adds a
verification step worth doing before trusting a generated table entry
for a call known to have shifted post-3.1.

## C. Phase 2 — dos.library file I/O + volumes/assigns: task breakdown

Scope: dos.library file I/O (`Open`/`Read`/`Write`/`Seek`/`Close`,
`Lock`/`UnLock`/`DupLock`, `Examine`/`ExNext`, `Input`/`Output`,
`IoErr`/`SetIoErr`, `CurrentDir`/`ParentDir`), the two-tier
volume/assign model (`-V` host-dir mappings, `-a` assigns, multi-assign
search order, auto-assign fallback), Amiga path semantics (`:`/`/`,
case-insensitive lookup over a case-sensitive host FS), BPTR/BSTR
handling, guest argument passing, and the minimal `exec.library`
`OpenLibrary`/`CloseLibrary` stub needed so real programs can obtain
the dos base instead of Phase 1's pre-seeded `A6`.

vamos escape hatches to port, not re-solve: (a) vamos auto-creates a
**fake library** for any `OpenLibrary` of a library it doesn't
implement, whose vectors all trap with a clear "unimplemented"
diagnostic — our `UNKNOWN_SLOT` prefill is the same idea at the vector
level; T12 extends it to whole libraries. (b) vamos can also load a
**real Amiga library binary** via its segment loader and run it on the
CPU (it uses this for the math libraries). That passthrough needs
`LoadSeg` + exec library-node plumbing and is explicitly deferred to
Phase 3 — but T12's fake-lib registry must be shaped so a
real-library-backed base can slot in later. Math libraries (mathffp/mathieee) are deferred with that note.
**Resolved (2026-08-18, verified against the crate source, not just its
docs)**: the `m68k` crate has full FPU support — a complete `fpu` module
(80-bit extended-precision softfloat engine, FPCR rounding modes,
exception accumulation, transcendentals), always compiled in, not
feature-gated. `CpuCore.fpu_present: bool` is independent of `CpuType`,
covering both the discrete 68881/68882 coprocessor and the on-chip
68040/68060 FPUs (`decode.rs` explicitly handles the "68020/030 without
an attached 68881/68882" no-FPU case). `M68kCpu::new` currently selects
`CpuType::M68000` with no FPU wired up — that's a Phase 3 configuration
task (pick a `CpuType`/`fpu_present` combination once a call needs it),
not a crate-capability gap. Whether Phase 3 needs FPU emulation at all
is still a scope question (mathffp/mathieeesingbas are themselves
software-implemented and may not need one; real-library passthrough of
mathieee doubles might), not a tooling one.

Dependency order: **T7, T8, T9 in parallel** (disjoint files, no shared
interfaces beyond what Phase 1 already exports) → **T10, T11, T12 in
parallel** (each depends on a subset of T7-T9) → **T13** → **T14**.

- **T7 — LVO metadata tables + registration by name.** New module
  `crates/volamos-core/src/lvos/` with an `LvoEntry` struct (`name`,
  `lvo: i32`, argument registers in order — reuse `DataRegister`/
  `AddressRegister` from `cpu.rs`) and a generated `lvos/dos.rs` table
  for dos.library (full table, not just implemented calls — unknown-
  call diagnostics get real names for free). Generator: a standalone
  script under `tools/` (Python or a small Rust bin, not a workspace
  member) that parses the AROS `dos_lib.sfd` and emits the Rust file
  with a provenance header, per the fd/SFD decision above. Extend
  `LibraryTable` with a `register_by_name(mem, base, table, "Open",
  handler)` convenience that looks up the LVO from the table, and make
  `DispatchError::UnknownCall` candidates resolve through the table to
  print `dos.library/Lock` instead of a raw offset. Keep the existing
  `register` untouched (tests use it).
- **T8 — Guest heap + BPTR/BSTR/C-string helpers.** New module
  `guestmem.rs`: a simple allocator (free-list or bump-with-free over
  a reserved guest heap region above the loaded program, below the
  stack) so handlers can allocate guest-visible structures
  (`FileHandle`, `FileInfoBlock`, string buffers). Not `AllocMem`
  fidelity — no `MemHeader` chains yet (Phase 3); just
  `alloc(size) -> u32` / `free(addr)` with 4-byte alignment. Move
  `read_c_string` out of `dispatch.rs` into it; add `write_c_string`,
  BPTR conversion (`bptr = addr >> 2` and back), and BSTR read/write
  (length-prefixed, 255 max). This forces the first real memory-layout
  decision (heap placement between load end and stack base in the
  1 MiB `FlatMemory`); `Runtime::new`'s stack setup moves onto it.
- **T9 — Volume/assign manager + path translation.** New module
  `vfs.rs`, pure host-side (no `Cpu`/`AddressSpace` dependency —
  fully unit-testable with tempdirs). `VfsConfig`: volume map
  (`name -> host dir`), assign map (`name -> list of Amiga paths`,
  multi-assign search order), auto-assign fallback root, current
  directory (an Amiga path). Resolution: split on `:`; leading `/`
  components as parent-dir; assign expansion (recursive, with a depth
  limit) before volume lookup; then per-component case-insensitive
  matching against real host `read_dir` listings (prefer exact match,
  else unique case-insensitive match, else not-found), preserving the
  host's on-disk case for created files. API sketch:
  `resolve(&self, amiga_path: &str, mode: ResolveMode) -> Result<HostPath, VfsError>`
  where `ResolveMode` distinguishes "must exist" (Open MODE_OLDFILE,
  Lock) from "parent must exist" (MODE_NEWFILE). Mirror vamos's
  semantics wherever this description is ambiguous — vamos is the
  behavioural reference until the Phase 4 oracle harness says
  otherwise.
- **T10 — File I/O handlers** (after T7+T8+T9). `dosfile.rs`: a
  host-side registry mapping guest `FileHandle` structs to
  `std::fs::File`/stdin/stdout, plus handlers for `Open` (MODE_OLDFILE
  1005 / MODE_NEWFILE 1006 / MODE_READWRITE 1004), `Read`, `Write`,
  `Seek` (OFFSET_BEGINNING/CURRENT/END, returns *old* position),
  `Close`, `Input`, `Output`, `IoErr`, `SetIoErr`. Per-run IoErr state
  lives with the registry; every handler sets it faithfully
  (ERROR_OBJECT_NOT_FOUND 205, ERROR_OBJECT_EXISTS 203, etc. — map
  from `std::io::ErrorKind` in one place). `Runtime`'s current
  `out: &mut dyn Write` becomes the `Output()` default handle rather
  than a PutStr-only sink; `PutStr` is reimplemented as a write to
  `Output()` and registered from the T7 table.
- **T11 — Locks, Examine/ExNext, directory traversal** (after T8+T9;
  parallel with T10). `Lock`/`UnLock`/`DupLock` (SHARED_LOCK/
  EXCLUSIVE_LOCK; a lock is a guest struct wrapping a resolved host
  path + our lock id), `Examine`/`ExNext` filling a guest
  `FileInfoBlock` (BSTR `fib_FileName`, `fib_DirEntryType` sign
  convention, `fib_Size`, `fib_Date` — use a fixed epoch-derived
  DateStamp now and note it: Phase 4 freezes virtual time anyway),
  `ParentDir`, `CurrentDir` (updates the VFS cwd). ExNext keeps a
  host `read_dir` iterator keyed by lock id, sorted deterministically
  so parity runs are stable.
- **T12 — Process startup, argument passing, exec OpenLibrary stub**
  (after T7+T8). Replace Phase 1's pre-seeded `A6`: reserve a fake
  ExecBase in the trap-table region, write its address at guest
  location 4 (inside the reserved region — layout must keep address
  4 clear of any jump table), implement `OpenLibrary` (LVO -552) /
  `OldOpenLibrary` (-408) / `CloseLibrary` (-414) returning registered
  bases by name, with the vamos-style escape hatch: unknown library
  names get an auto-created fake base whose vectors all produce named
  "unimplemented library" diagnostics. AmigaOS startup convention:
  `A0` = command-line buffer (args joined, `\n`-terminated), `D0` =
  its length; wire `Options::guest_args` (currently dead code in
  `main.rs`) through `Runtime::new` (signature grows a start-config
  struct — this is the one cross-cutting API change, so T12 owns
  editing `Runtime::new` and T10/T11 must not touch it). Update the
  `hello` fixture convention notes. `ReadArgs` itself is a stretch
  goal here, not a gate — real SAS/C-era binaries parse `A0`/`D0`
  themselves via startup code, which is the corpus Phase 2 targets.
- **T13 — CLI surface for volumes/assigns** (after T9+T12). Extend the
  hand-rolled parser in `crates/volamos/src/main.rs`: repeated
  `-V NAME:hostdir`, repeated `-a NAME:target[+target...]`,
  `--cwd AMIGAPATH`, `--auto-assign HOSTDIR`; defaults mirroring vamos
  (`SYS:`/`root:` conventions only insofar as tests need them — don't
  invent a config-file format this phase). Build the `VfsConfig`, pass
  guest args through. Usage text updated; the "args ignored" note
  deleted.
- **T14 — Phase 2 fixtures + end-to-end tests** (after everything).
  New fixtures in the `hello.s` + `gen_*.py` dual style: (1) write a
  file then read it back and print it; (2) Lock + Examine/ExNext a
  directory and print entries; (3) echo its command line. Integration
  tests in `crates/volamos/tests/` covering: volume mapping,
  assign resolution incl. multi-assign order, case-insensitive lookup
  hitting a mixed-case host tree, MODE_NEWFILE creation, IoErr on
  missing file (guest prints the code), args round-trip. Wired into
  the existing CI workflow. This is Phase 2's "done" criterion.

Worker guidance (same execution model as Phase 1): T7/T8/T9 can go to
three workers immediately; T10/T11/T12 to three workers once their
inputs land (T12 is the only one that edits `Runtime::new` and
`dispatch.rs` structurally — sequence T10/T11 merges around it or land
T12 first within the second wave); T13/T14 are small, sequential
finishers.

## Phase 2 as built — verification notes (2026-08-18)

Phase 2 is complete, committed, and pushed, one commit per stage
(T7+T9 60184dd, T8 8d60f5a, T12 9ecfc69, T10 0c56974, T11 e792870,
T13 54a8542, T14 7d9c0c2). All of `cargo build`, `cargo test
--workspace` (124 core unit tests + 23 CLI unit tests + 15
integration tests), `cargo fmt --all --check`, and `cargo clippy
--all-targets -- -D warnings` are clean; still zero dependencies
beyond `m68k = "=0.10.14"`. Where the implementation diverged from
the T7-T14 text above, the code is authoritative:

- **T7 source substitution**: AROS does not check in a generated
  `dos_lib.sfd`; `tools/gen_lvos.py` reads the equivalent facts from
  `rom/dos/dos.conf` (and `rom/exec/exec.conf` for T12) at commit
  `d649ad4cd366bdcfe226ad70d5720c192cfe4653` instead — same
  name/bias/register facts, same facts-only extraction, provenance
  headers in the generated `lvos/dos.rs` (162 entries) and
  `lvos/exec.rs`. All spot-checked LVOs matched published values.
- **Module layout added**: `lvos/` (`LvoEntry`, `ArgReg`, generated
  tables), `guestmem.rs` (`GuestHeap`, 64 KiB stack top region,
  c-string/BPTR/BSTR helpers), `vfs.rs` (pure host-side volumes/
  assigns/auto-assign/cwd, `resolve_with_amiga_path`), `dosfile.rs`
  (`DosState`, file handles, IoErr, error-code mapping), `doslock.rs`
  (locks, Examine/ExNext, CurrentDir/ParentDir).
- **T12**: `Runtime::new(cpu, mem, StartConfig { entry, load_end,
  args })`; heap runs from `load_end` to the stack base; guest args
  are passed AmigaOS-style (space-joined, `\n`-terminated heap
  buffer, `A0`/`D0`). `EXEC_LIBRARY_BASE = 0x0F00`, AbsExecBase
  written at guest address 4; OpenLibrary/OldOpenLibrary/CloseLibrary
  registered from the generated exec table. The vamos escape hatch is
  ported: OpenLibrary of an unknown name auto-creates a fake base
  (4 KiB heap-carved jump-table block prefilled with a shared
  fake-vector slot) that fails with a named diagnostic only when a
  vector is actually called; `LibraryRegistry` is shaped for Phase
  3's real-library passthrough. **Deviation**: `A6` is still seeded
  with `DOS_LIBRARY_BASE` as a documented compatibility shim for the
  Phase 1 `hello` fixture — the real location-4 + OpenLibrary flow is
  fully functional (the three T14 fixtures use it) and the seed can
  be dropped once `hello` is retired or rebuilt.
- **T11 DateStamp**: fixed all-zero `ds_Days/ds_Minute/ds_Tick`, as
  planned, pending Phase 4's frozen virtual time. ExNext listings are
  byte-sorted for deterministic parity runs.
- **T13**: `-V/--volume`, `-a/--assign` (multi-target with `+`),
  `--cwd`, `--auto-assign`; a Vfs is only installed when at least one
  such flag is given. `--cwd` defaults to the first volume's root,
  else the first assign's root, else `root:`.
- **`RAM:` has no special treatment** (confirmed with Simon
  2026-08-18): it is just another volume name, resolved the same way
  as any other unmapped volume — via `-V`/`-a`/`--auto-assign`, or a
  clean `IoErr` if none covers it. This matches vamos's own behavior
  exactly (checked against vamos's docs: vamos aborts on an unmapped
  volume unless Auto Assign is enabled, with no ramdisk special-case
  either) and the project's general "port vamos's escape hatches, don't
  invent new ones" stance. Known practical wrinkle: real hardware
  auto-mounts `RAM:` at boot, so some real-world scripts/tools assume
  it exists without ever assigning it — under volamos those need an
  explicit `-V RAM:<hostdir>` or `--auto-assign` today. Considered and
  rejected: having volamos auto-provide a default host-backed `RAM:`
  (e.g. a managed temp directory) unless overridden — decided against,
  since it would mean volamos silently creating/managing filesystem
  state the user didn't ask for, which cuts against the explicit
  everything-is-mapped-by-the-invoker design used everywhere else in
  the volume/assign model.
- **T14**: fixtures `filetest`/`dirtest`/`echoargs` in the dual
  `.s` + `gen_*.py` style, sharing `fixtures/amiga_asm.py` (a small
  two-pass assembler helper the generators use; vasm still not
  required). 8 end-to-end tests drive the CLI binary across volume
  mapping, NEWFILE round trip, IoErr failure paths, multi-assign
  order, case-insensitive lookup, and args round trip. No
  volamos-core bugs surfaced while writing them.
- **ReadArgs**: stretch goal not taken; deferred to Phase 3 as
  recorded in the clarifying questions. `Open("CONSOLE:")`/`Open("*")`
  are likewise not yet special-cased; `Input()`/`Output()` defaults
  cover the current corpus.

## Phase 3 — exec.library essentials + utility.library

Scope: real `AllocMem`/`FreeMem`/`AllocVec`/`FreeVec`/`AvailMem` over a
proper guest allocator (replacing T8's private heap; programs that
inspect `MemHeader`/`MemChunk` are the known edge case), list/node and
message-port primitives to the degree single-threaded CLI tools touch
them, task/signal basics (`FindTask(NULL)`, `SetSignal`, `Wait`,
`SetExcept` minimally), host SIGINT/SIGTERM → `SIGBREAKF_CTRL_C`
delivery and dos-side `CheckSignal` behaviour, stack-size handling
(`--stack`, `StackSwap`, the stack-overflow class of bugs vamos hits),
utility.library (tag lists `GetTagData`/`NextTagItem`/`FindTagItem`,
`Stricmp`/`Strnicmp`, date helpers), `LoadSeg`/`UnLoadSeg` (needed for
`System()`-adjacent work and for the real-library passthrough escape
hatch), and `System()`/`Execute` for tools that shell out. Key
decisions/risks: allocator fidelity vs simplicity (start flat,
add MemHeader emulation only when a corpus binary trips on it).

**Math libraries — corrected 2026-08-18 (ROM vs. disk residency
checked before committing to an approach).** Simon flagged that the
"just `LoadSeg` the original binaries" plan needed verifying: if a
library is ROM-resident, there is no standalone disk file to ever
`LoadSeg` in the first place, real Workbench 3.1 media included, and
the only way to obtain the actual code would be extracting it from a
Kickstart ROM dump — a much bigger licensing question than anything in
the fd/SFD analysis above (Kickstart ROM images are Cloanto/Hyperion
copyrighted binary code, not extractable facts), and one this project
has deliberately not taken on (see Phase 4's `REAL_ROM_B64` opt-in-only
treatment of ROM images). Checked against the V37-era RKRM's *Math
Libraries* chapter (explicit "resides in ROM" / "resides on disk"
statements per library) and cross-referenced against the NDK 3.2
autodoc set (covers V40–V47; no evidence of a residency change, and
confirms the complete real library list):

- **ROM-resident — no disk file exists at all; real-library
  passthrough is not possible for these**: `mathffp.library`;
  `mathieeesingbas.library` (ROM-resident since V36, i.e. still ROM in
  our V40/3.1 target). If a corpus binary ever needs these, the only
  options are a from-scratch Rust reimplementation (both are simple,
  fully public numeric formats — 32-bit FFP and IEEE-754 single, no
  Commodore source needed to reimplement the arithmetic itself) or
  requiring a user-supplied Kickstart ROM dump, at which point it's
  arguably simpler to lean on Phase 4's Copperline-with-real-Kickstart
  path instead of a bespoke ROM-extraction mechanism here.
- **Disk-resident under `LIBS:` — real-library passthrough via
  `LoadSeg` remains viable, copyable from a genuine Workbench 3.1
  install disk**: `mathtrans.library` (FFP transcendental),
  `mathieeesingtrans.library`, `mathieeedoubbas.library`,
  `mathieeedoubtrans.library`.
- **`mathieeeextbas.library` does not exist.** Absent from the
  complete NDK 3.2 autodoc library list (which does include all six
  real math libraries above) — the original proposal's mention of it
  was a mistake, not a deferred scope item. Drop it from consideration
  entirely rather than treating it as "not yet implemented."

This doesn't change Phase 3's task list: math library support was
already gated on corpus need, not built by default, and remains so —
it just means "when a corpus binary needs `mathffp`/`mathieeesingbas`
specifically, reimplement natively" rather than "LoadSeg it," while
the other four stay LoadSeg-viable as originally planned. The `m68k`
crate's FPU support (confirmed present, see the T12 note above) is
still relevant for a from-scratch `mathieeesingbas`/native-FFP
implementation choosing to use real FPU opcodes rather than a pure
software path, and remains available for LoadSeg'd passthrough of the
four disk-resident libraries too, if their disassembly turns out to
use 68881 instructions directly.

Metadata tables for exec/utility come from the same T7 `.conf`-reading
codegen tool (`exec.conf`, `utility.conf`).

## Phase 3 as built — verification notes (2026-08-18)

Phase 3 is complete, committed, and pushed, one commit per stage
(T15 ce6c3bc, T16 587b957, T17 c36172d, T18 875cf93, T19 3fb371a,
T20 2da8233, T21 a74fb9c, T22 dea1659). All of `cargo build`,
`cargo test --workspace` (219 core unit tests + 33 CLI unit tests + 22
integration tests across six files), `cargo fmt --all --check`, and
`cargo clippy --all-targets -- -D warnings` are clean; still zero
dependencies beyond `m68k = "=0.10.14"`. Math libraries were not
implemented, stubbed, or scaffolded, per the residency correction
above. Stage commits:

- **T15 (`ce6c3bc`)** — generated `lvos/utility.rs` (44
  entries) from AROS `rom/utility/utility.conf` via `tools/gen_lvos.py`,
  same provenance discipline as T7.
- **T16 (`587b957`)** — `execmem.rs`: `AllocMem`/`FreeMem`/`AllocVec`/
  `FreeVec`/`AvailMem` over the *same* `GuestHeap` T8 built (flat, no
  `MemHeader`/`MemChunk` emulation, exactly as scoped — "start flat").
  8-byte size rounding at the call boundary; `FreeMem` fails loudly on
  size mismatch or unknown/double-freed blocks (bug-catching posture);
  `AllocVec` uses an 8-byte in-guest size header. (This stage was
  recovered and committed by the coordinating session after the first
  orchestrator run died to a session limit; independently re-verified.)
- **T17 (`c36172d`)** — `utility.rs` handlers: `GetTagData`/
  `FindTagItem`/`NextTagItem` (full `TAG_MORE`/`TAG_SKIP`/`TAG_IGNORE`
  traversal, NULL list legal), `Stricmp`/`Strnicmp`/`ToUpper`/`ToLower`
  (Amiga "international" Latin-1 case convention, documented as the
  no-locale default), `Amiga2Date`/`Date2Amiga`/`CheckDate` (seconds
  since 1978-01-01, which was a Sunday; `wday` 0 = Sunday).
  `UTILITY_LIBRARY_BASE = 0x0C00`, in the reserved-region gap between
  the dos and exec jump tables; registered with `LibraryRegistry` so
  `OpenLibrary("utility.library")` resolves to it.
- **T18 (`875cf93`)** — `execlist.rs`: `AddHead`/`AddTail`/`Remove`/
  `RemHead`/`RemTail`/`Insert`/`Enqueue`/`FindName` operating directly
  on guest `struct List`/`Node` memory with the real sentinel layout
  (guest code that walks the structures itself sees real-AmigaOS bytes);
  single-threaded `CreateMsgPort`/`DeleteMsgPort`/`PutMsg`/`GetMsg`/
  `ReplyMsg` (non-blocking `GetMsg`, no signaling). `AddPort`/`RemPort`/
  `FindPort` were minimal here (no public port registry; `FindPort` returned
  NULL, per the fixed "no cross-process IPC" non-goal); a real public port
  list followed with issue #629. `init_list_header`
  is the public `NewList` equivalent.
- **T19 (`3fb371a`)** — `exectask.rs`: a real 92-byte guest `struct
  Task` allocated at `Runtime::new` time (guest memory is the sole
  signal-state authority; maintained fields: `ln_Type`/`ln_Name`,
  `tc_SigAlloc` init `0x0000FFFF`, `tc_SigWait`, `tc_SigRecvd`,
  `tc_SigExcept`, and — from T20 — `tc_SPLower`/`tc_SPUpper`).
  `FindTask(NULL)` returns it; non-NULL names return 0 (single-tasking).
  `SetSignal`/`SetExcept`/`AllocSignal`/`FreeSignal`/`Signal` per the
  real contracts; `Wait` returns the satisfied subset or **fails loudly
  if it would block forever** (vamos-style trap on unrunnable waits).
  Host SIGINT/SIGTERM → `SIGBREAKF_CTRL_C` via a hand-rolled
  `#[cfg(unix)]` `signal()` binding (no new dependency) setting an
  atomic that `Runtime::run` folds into `tc_SigRecvd` once per
  dispatched trap (documented granularity: compute-bound loops see it
  only at their next library call); installation is explicit
  (`install_host_break_handler()`, called by the CLI, never by
  `Runtime::new`). `dos.library` `CheckSignal` returns-and-clears
  masked pending signals. `CreateMsgPort` now fills `mp_SigTask`.
- **T20 (`2da8233`)** — stack handling: `StartConfig::stack_size`
  (default 64 KiB, clamped to a 4096-byte minimum), CLI `--stack SIZE`
  with `K`/`M` suffixes; `tc_SPLower`/`tc_SPUpper` populated;
  `StackSwap` (LVO -732) swaps `A7` + task bounds with the guest
  `StackSwapStruct`, keeping `stk_Pointer` values in "nothing pending"
  form (+4 adjustment) and re-pushing the return address onto the new
  stack so the generic post-dispatch RTS works — round-trip proven by
  test. `Runtime::run` checks `A7` against the (StackSwap-aware) task
  bounds once per dispatched trap, failing with `DispatchError::
  StackOverflow` naming `A7`, the bounds, and `--stack` — the vamos
  stack-overflow bug class, caught loudly. `NewStackSwap` left
  unregistered. This commit also serializes `exectask`'s host-break
  tests behind a test-only mutex, fixing a parallel-test race on the
  global pending-break atomic found during orchestrator re-verification.
- **T21 (`a74fb9c`)** — `dosseg.rs`: `LoadSeg` builds a **real BPTR
  seglist** (per-hunk `GuestHeap` blocks framed
  `[ULONG length][BPTR next][payload]`, BPTR addressing the link field,
  RELOC32 applied against payload addresses, BSS zero-filled), resolves
  paths through the Vfs with `Open(MODE_OLDFILE)` semantics, sets
  `IoErr` (`ERROR_OBJECT_NOT_FOUND`; `ERROR_FILE_NOT_OBJECT` (121) for
  a non-hunk file) and returns 0 on failure. `UnLoadSeg(0)` is a legal
  no-op; unknown seglists fail loudly. `SystemTagList`/`Execute` route
  through a host-side runner hook (`Runtime::set_system_runner`) the
  CLI installs to run the resolved program as a **fresh nested
  `Runtime`** sharing the parent's Vfs config (vamos-style); without a
  runner they fail cleanly per the real return-value contracts (`System`
  → command exit code or -1; `Execute` → BOOL). Documented scope cuts:
  no `SYS_Input`/`SYS_Output`/`Execute` redirection yet; nested output
  goes to process stdout. Proven per the plan's requirement by loading
  arbitrary small hunk executables (in-test synthesized binaries and the
  new `systest` fixture), not any real AmigaOS library.
- **T22 (`dea1659`)** — fixtures + e2e (the phase's "done" criterion):
  `exectest` (AllocMem/AllocVec round trips, real
  `OpenLibrary("utility.library")` + `Stricmp`/`GetTagData`/`Strnicmp`,
  `FindTask`/`SetSignal` + `CheckSignal`), `recurse` (deep `bsr`
  self-recursion tripping the stack-overflow guard for real), plus
  T21's `systest` (nested `SystemTagList` execution with output
  interleaving and exit-code propagation). 5 new `phase3_e2e.rs` tests +
  4 `dosseg_e2e.rs` tests drive the actual CLI binary; CI's existing
  `cargo test --all` picks them up (no workflow change needed). SIGINT
  delivery is deliberately unit-test-only (no long-running fixture
  exists to make real delivery observable rather than racy — rationale
  documented in `phase3_e2e.rs`).

**`ReadArgs`/`FreeArgs` — implemented 2026-08-18** (`crates/volamos-core/
src/dosargs.rs`), ahead of Phase 4 rather than left deferred: the
empirical-corpus decision above flagged it as one of the few named gaps
since every real `C:` command template-parses its arguments this way.
Full template syntax (`/A/K/S/T/N/M/F`, dual keyword names, the
documented `/M`+trailing-`/A` tail-borrowing rule from `Copy`'s
`FROM/A/M,TO/A`), a from-scratch `ReadItem`-equivalent tokenizer
(quoting, the `*"`/`*n`/`*e`/`**` escapes), and all six `ReadArgs`-
specific `IoErr()` codes (114–119). Default source only (`rdargs ==
NULL`, reading the same `A0`/`D0` command-line buffer `Runtime::new`
already builds); a caller-supplied `RDArgs` with its own `RDA_Source`
is accepted only as a `FreeArgs`-bookkeeping identity, not as an
alternate string to parse — no real `C:` command needs that. `/T`
(toggle) follows the NDK autodoc's simpler "flips on each occurrence"
behavior over an older RKRM passage describing an explicit `On`/`Off`
value, since no known real template uses `/T` either way. 14 tests
(13 direct-call unit tests over the parsing/materialization logic, one
real A-line trap-dispatch end-to-end test for the register convention).
**Flagged by Simon (2026-08-18) as needing real-oracle comparison
testing before being trusted** — implemented from RKRM/NDK docs alone,
not yet validated against real AmigaOS or an independent
implementation; revisit once Phase 4's real-Kickstart oracle
(Copperline/amiberry) is available.

**`ParsePattern`/`ParsePatternNoCase`/`MatchPattern`/
`MatchPatternNoCase` — implemented 2026-08-18**
(`crates/volamos-core/src/dospattern.rs`), the wildcard-matching engine
`List`/`Copy`/`Delete`/`Dir` and effectively every other `C:` command
with a filename argument rely on. Full grammar (`?`, `#atom` repeat,
`~atom` negation, `[...]`/`[~...]` classes with ranges, `(a|b|c)`
alternation, `%` empty alternative, `'` escaping -- correctly scoped to
only activate before an actual wildcard character, per the real
semantics rather than the naive reading). Tokenized pattern buffers use
this runtime's own self-delimiting byte encoding rather than the real
(explicitly "internal") one, since `ParsePattern`/`MatchPattern` are
only ever exchanged with each other; decoding reads directly from guest
memory rather than via a NUL-terminated string read, since the encoding
embeds raw `0x00` bytes a naive `read_c_string` truncates on (caught by
the end-to-end trap-dispatch test, not the pure-Rust unit tests -- a
good reminder that in-process unit tests over the parsing logic don't
exercise the guest-memory marshalling code path at all). Scoped
deviation: `~atom` matches against the *whole remainder* of the string
rather than some arbitrary prefix, matching every real-world `~` usage
this project's corpus is expected to hit (`~(#?.info)`, always the
pattern's tail) but not a `~` with trailing atoms after it. **Not yet
implemented**: `MatchFirst`/`MatchNext`/`MatchEnd` (the `AnchorPath`/
`AChain`-based recursive directory scanner built on top of this engine)
-- deliberately split out as its own follow-up, since real struct-layout
fidelity for `AnchorPath`/`AChain` (guest programs read `ap_Info`/
`ap_Current->an_Lock` directly, unlike `ReadArgs`'s opaque `RDArgs`) is
a distinct chunk of work from the matcher itself. 12 tests (11 direct
unit tests over the parser/matcher, one real A-line trap-dispatch
end-to-end test).

Known deviations/deferrals, all documented in-module: no
`MemHeader`/`MemChunk` guest structures (flat allocator, per plan); no
public message-port registry (`FindPort` → NULL; since added, #629); signal exceptions
(`SetExcept`) tracked but never delivered; stack/host-break checks
happen at library-call granularity only; `NewStackSwap` and
`System()` I/O-redirection tags unimplemented pending corpus need.
The `since`-version field proposed above remains future work — Phase 3
picked its calls from the plan's own scope list rather than needing a
version-gated filter yet.

**First empirical corpus run — 2026-08-18** (`crates/volamos-core/src/
{dosstr,execmem,execfmt,dosvar,dosprintf}.rs`): ran the real Workbench
3.1.4 `C:/Version` binary (extracted from `~/src/amibake/assets/
hyperion/AmigaOS-3.1.4-A500_A600_A2000.zip`'s `Workbench3_1_4.adf`,
kept outside this repo per the never-vendor policy) end to end for the
first time, adding whatever `dos.library`/`exec.library` calls it hit
that weren't implemented yet: `StrToLong` (decimal string parsing);
`CopyMem`/`CopyMemQuick` (raw memory copy, added to `execmem.rs`);
`RawDoFmt` (the `printf`-like formatter every AmigaOS C startup library
builds `sprintf`/`Printf` on top of -- the first handler in this
runtime that steps the CPU itself mid-handler to call back into a real
guest `PutChProc` subroutine, rather than only reading/writing
registers and memory); `SetVar`/`GetVar`/`DeleteVar` (local shell
variables only, no `ENV:`-backed global storage -- see `dosvar.rs`'s
module docs); `VPrintf`/`VFPrintf` (built on `RawDoFmt`'s shared
`render_format` core, but writing straight to `Output()`/a file handle
instead of a guest callback). `Version` now runs to completion (exit
code 0) and prints real formatted output via `VPrintf`, but the
version *numbers* themselves are wrong (`Kickstart 40960.40960,
Workbench 0.0` -- `40960` is `0xA000`, this runtime's "unknown call"
trap-table sentinel value): `Version` reads `lib_Version`/`lib_Revision`
directly off the fake `exec.library`/`dos.library` library `Node`
structs, which this runtime has never populated with real values.
That's a distinct, not-yet-scoped gap (real library-Node field
fidelity) surfaced by this run, not a defect in the calls just added.
20 new tests across the five modules (each with at least one real
A-line trap-dispatch end-to-end test, not just direct-call unit tests
-- `dospattern.rs`'s `ParsePattern`/`MatchPattern` work already showed
that in-process unit tests over parsing/formatting logic alone miss
guest-memory-marshalling bugs a real dispatch path catches).

**Follow-up, same day — fully resolved**: `Version` now prints
`Kickstart 40.10, Workbench 40.10`, matching the documented KS/WB 3.1
target, via four incremental fixes to `Runtime::new` (all in
`dispatch.rs`), each found by hand-disassembling the guest code around
the relevant call site (no disassembler is wired into this runtime
yet -- see the new `project-snoopdos-feature-idea` follow-up this
prompted, below):

1. `write_library_node` writes a real `struct Library` header
   (`lib_Node.ln_Type` = `NT_LIBRARY`, `lib_Version`/`lib_Revision` =
   40/10) at `DOS_LIBRARY_BASE`/`EXEC_LIBRARY_BASE`/
   `UTILITY_LIBRARY_BASE`, instead of leaving that memory sentinel-
   filled. Fixed the Kickstart *version* number alone (`40`, was
   `40960`/`0xA000`).
2. `TRAP_TABLE_SIZE` grew from `0x1000` to `0x1200` and
   `write_library_list_nodes` builds a real, walkable
   `ExecBase.LibList` (a real `struct List`, at the true NDK-documented
   offset 378 from `EXEC_LIBRARY_BASE` -- `EXEC_BASE_LIBLIST_OFFSET`,
   whose doc comment has the full field-by-field offset derivation)
   linking real nodes for `dos.library`/`exec.library`/
   `utility.library`, reusing `execlist.rs`'s own `List`/`Node`
   primitives (`init_list_header`/`add_tail_impl`, the latter now
   `pub(crate)`) rather than reimplementing list-splicing. Turned out
   not to be what `Version`'s own Kickstart-line report needed (see
   #4), but is real, generally useful `ExecBase` fidelity for any
   *other* corpus binary that walks library lists (confirmed via the
   disassembly that guest code doing exactly this exists and runs,
   just for a different purpose than first assumed).
3. `version.library` -- a real, if lesser-known, AmigaOS library
   `Version` opens (confirmed by temporarily logging every
   `OpenLibrary` call's requested name) purely to read its own
   `lib_Version`/`lib_Revision` as a stand-in for "the OS release
   version" -- is now a fourth real registered library base
   (`VERSION_LIBRARY_BASE`), with the same header treatment as #1. No
   LVOs registered for it since nothing was seen calling into it, only
   reading its header. Fixed the `Workbench 40.10` line completely.
4. The Kickstart *revision* number turned out to come from neither
   `lib_Revision` nor a `LibList` search: `SoftVer`
   (`EXEC_BASE_SOFTVER_OFFSET` = 34, right after `struct Library`),
   documented in the NDK as "kickstart release number (obs.)" -- a
   single legacy `UWORD`, not a version/revision pair -- is what
   `Version` actually reads for its second Kickstart number. Confirmed
   empirically by writing a distinguishing test value there. A useful
   general lesson recorded alongside this: `EXEC_LIBRARY_BASE`'s entire
   `struct ExecBase` span (`LIB_STRUCT_SIZE` through
   `EXEC_BASE_LIBLIST_OFFSET`) is now explicitly zeroed before any of
   the above overlays their own fields, so any *other* unpopulated
   `ExecBase` field a future corpus binary reads gets a clean,
   unsurprising `0` instead of the sentinel prefill's `0xA000` trap
   opcode pattern.

Also prompted, and immediately implemented (2026-08-19), a
`SnoopDos`-style CLI flag: `-s`/`--snoop` (`crates/volamos/src/
main.rs`), built on a new `CallInfo::detail: Option<String>` field
(`dispatch.rs`) and a `HandlerContext::call_detail` slot handlers can
fill in. `OpenLibrary`/`OldOpenLibrary` and dos.library's `Open` now
populate it (e.g. `library "version.library" -> base 0x00000200
(real)`); `--snoop` prints only those lines, `--verbose` shows them
inline alongside its existing per-call trace. Exactly the tool that
would have made the four fixes above faster to find instead of
hand-adding and removing temporary `eprintln!`s in `open_library_handler`/
`RawDoFmt`/`CopyMem` -- reach for it first on the next corpus binary
that needs this kind of diagnosis.

**`MatchFirst`/`MatchNext`/`MatchEnd` — implemented 2026-08-19**
(`crates/volamos-core/src/dosanchor.rs`), prompted by the real
Workbench 3.1.4 `C:/Type` binary: even a plain non-wildcard filename
argument goes through `MatchFirst` in real AmigaOS (per its own
documented behavior, a `Lock()` on the object directly), so `Type`
needed this before it could open anything at all. Real, byte-accurate
`struct AnchorPath`/`struct AChain` (NDK `dos/dosasl.h`) in guest
memory (unlike `ReadArgs`'s opaque `RDArgs` anchor -- real guest code
reads `ap_Info`/`ap_Current->an_Lock` directly). Scoped to a single
wildcard component (split at the pattern's last `/`/`:`) but with
*full* `APF_DODIR` recursive descent reapplying that same pattern at
every directory level -- covers the NDK's own `ScanDirectories()`
worked example completely. `APF_DIDDIR` restores `ap_Info` to the
just-exited directory's own descriptor (`ScanLevel::self_name`) before
signaling, matching the documented `"leaving %s"` example precisely --
an early version of this got that wrong (leaving stale info from the
last file matched inside the directory) and was caught only by a
dedicated recursive-descent test, not the simpler single-level ones.

**Found and fixed a real, pre-existing bug while building this**:
`doslock.rs`'s `fill_fib` wrote `fib_FileName`/`fib_Comment` as
length-prefixed BSTRs, but the real NDK `struct FileInfoBlock`
declares both as plain `NUL`-terminated `TEXT[]` buffers -- confirmed
against `dos/dos.h` directly. This silently affected `Examine`/`ExNext`
too, not just the new `MatchFirst` code; only surfaced now because
`Type`'s own algorithm (`MatchFirst` → `CurrentDir` into the matched
lock → `Open(ap_Info.fib_FileName, ...)`) was the first real corpus
binary to read `fib_FileName` back out as a plain string. The
Phase 2 `dirtest` fixture (`fixtures/dirtest.s`/`gen_dirtest.py`) had
independently been written to *expect* the BSTR encoding, so it never
caught this -- both the fixture and `fixtures/amiga_asm.py` (a new
`move_b_d_to_postinc` opcode helper, needed for the corrected copy
loop) were fixed and regenerated alongside the runtime fix. Recorded as
a reminder that a fixture can quietly enshrine an implementation bug
it was originally written *against*, rather than against the real
spec -- `docs/plan.md`'s Phase 4 three-oracle harness is exactly the
kind of check that would have caught this far earlier.

8 new tests in `dosanchor.rs` (unit-level non-wildcard/wildcard/
overflow/recursive-descent coverage, plus one real trap-dispatch
end-to-end test), plus the two corrected `doslock.rs` unit tests and
the regenerated `dirtest` fixture's own e2e coverage in
`crates/volamos/tests/phase2_e2e.rs`.

**`FGetC`/`FPutC`/`UnGetC`/`FRead`/`FWrite`/`FGets`/`FPuts`/
`WriteChars`/`Flush`/`SetVBuf` — implemented 2026-08-19**
(`crates/volamos-core/src/dosbuf.rs`), the last gap in `Type`'s own
call chain: after `MatchFirst` + the `fib_FileName` fix above, `Type`
opens the matched file and reads it via buffered I/O rather than raw
`Read()`. Real AmigaOS gives every `FileHandle` a `SetVBuf`-configurable
internal buffer purely as a host-round-trip optimization -- since this
runtime's `DosState::read`/`write` already reach the host file
immediately with no intermediate layer to bypass, `SetVBuf` and `Flush`
are correctness-preserving no-ops (always report success/`DOSTRUE`).
The one piece of real, observable state is `UnGetC`'s one-byte
pushback (`DosState::ungetc_buf`/`last_getc`), which `FGetC` consults
before touching the host file. `Type` now runs fully end-to-end against
the real corpus binary:
```
$ volamos -V WORK:<vol> ~/amiga/wb314/full/C/Type WORK:hello.txt
Hello from volamos!
This is a test file.
```
8 new end-to-end trap-dispatch tests in `dosbuf.rs` (`FGetC` first-byte
and EOF, `FPutC` to `Output()`, `UnGetC`→`FGetC` pushback round-trip,
`FGets` line read, `FWrite`/`FRead` block-record semantics,
`Flush`/`SetVBuf` no-op success).

**`SelectInput`/`SelectOutput` — implemented 2026-08-19**
(`crates/volamos-core/src/dosfile.rs`), found by running the real
`Type WORK:hello.txt TO WORK:out.txt` invocation: it opens the target
file, calls `SelectOutput` to make it the process's default output,
then writes every line via `VPrintf` (not `Write`/`FPutC` on an
explicit handle). `SelectOutput`/`SelectInput` didn't exist yet, and
worse, `VPrintf` and `PutStr` had both been hard-wired straight to
`ctx.out` (real host stdout) regardless of any selection -- a Phase 1
simplification that was correct only because nothing had ever redirected
`Output()` before. Fixed by splitting `DosState`'s single `output_handle`/
`input_handle` fields in two: the *default*, stdin/stdout-backed handle
(`input_handle`/`output_handle`, used by `is_output_default`/`Close`'s
no-op case -- must never be repointed, or a direct `Write()` to a
`SelectOutput`-selected real file would get hijacked back to stdout) and
the *currently selected* one (`current_input`/`current_output`, what
`Input()`/`Output()` actually return, and what `SelectInput`/
`SelectOutput` repoint). `VPrintf`/`PutStr`/`VFPrintf` were all switched
to route through the same `dosbuf::write_bytes` helper `FPutC`/`FWrite`
already used, rather than three separate ad-hoc `ctx.out`-vs-`dos.write`
branches. `Type ... TO file` now writes only to the file, with clean
(empty) stdout:
```
$ volamos -V WORK:<vol> ~/amiga/wb314/full/C/Type WORK:hello.txt TO WORK:out.txt
$ cat <vol>/out.txt
Hello from volamos!
This is a test file.
Line three here.
```
3 new tests: 2 unit-level (`select_output`/`select_input` redirect and
report the previous handle, `is_output_default` unaffected by
selection), 1 end-to-end trap-dispatch test (`Open` → `SelectOutput` →
`PutStr`, asserting both the file contents and that `ctx.out` stays
empty).

**`Fault`/`PrintFault` — implemented 2026-08-19**
(`crates/volamos-core/src/dosfault.rs`), found next by running the real
`Type` against a directory argument: after printing its own `"TYPE
can't open %s"`, `Type` calls `PrintFault(IoErr(), "Type")` as its
final command-level error report -- the same pattern the Shell itself
uses (`PrintFault(cli_Result2, cmd)`, per `shell.md`) to surface a
command's overall result. Real `dos.library` keeps this message table
as localized resource strings (`dl_Errors`); this runtime hardcodes the
standard English text for the codes this runtime can actually produce
(plus the wider well-known `dos/dos.h` `ERROR_*` set, for future
corpus binaries), falling back to a generic `"Error N"` for anything
unrecognized -- matching `Fault()`'s own documented fallback. No
separate `pr_CES` error stream exists in this runtime, so both always
write to the current `Output()` selection (matching real pre-V45
AmigaDOS's own fallback when no error stream is configured). Confirmed
against the real binary -- no crash, and a plausible two-line report:
```
$ volamos -V WORK:<vol> ~/amiga/wb314/full/C/Type WORK:subdir
TYPE can't open subdir
Object not found
```
5 new tests in `dosfault.rs` (message-table lookup for a known and an
unknown code, `PrintFault` end-to-end with a header and with a
zero/no-op code, `Fault`'s buffer-fill-and-truncate behavior).

**`List` gap chain — implemented 2026-08-19.** Moved to the next real
corpus binary (`C:/List`) once `Type` ran cleanly end-to-end; found and
fixed six gaps in sequence, each surfaced only by the next one being
fixed:

- **`DateStamp`** (`crates/volamos-core/src/dosdate.rs`): fills the
  real `struct DateStamp` (`ds_Days`/`ds_Minute`/`ds_Tick`) from the
  host wall clock, via a fixed 2922-day Unix-epoch-to-Amiga-epoch
  offset. `now_as_datestamp()` is reused by `DateToStr`'s `DTF_SUBST`
  substitution below.
- **`AddPart`/`FilePart`/`PathPart`** (`crates/volamos-core/src/
  dospath.rs`): pure path-string functions -- no `Vfs` involved, per
  their own documented contract. `AddPart` reproduces the classic
  algorithm's three cases (colon resets to the device root, each
  leading `/` in the appended name pops one trailing component, then
  the remainder is appended with a `/` separator only if needed).
- **`IsFileSystem`** (`crates/volamos-core/src/dosfs.rs`): collapses to
  "does `name`'s device/volume resolve through the `Vfs` at all"
  (`ResolveMode::ParentMustExist`, so the exact object needn't exist),
  since this runtime only ever backs a path with a real host-directory
  volume (always a file system) or stdin/stdout (never reachable by a
  device string here in the first place). `"*"` (the console) is never
  a file system, per the RKRM's own `IsFileSystem34` workaround.
- **`NameFromLock`** (added to `crates/volamos-core/src/doslock.rs`):
  reuses `LockEntry::amiga_path` (already tracked for `CurrentDir`,
  T11) directly -- the lock that produced it already recorded the
  absolute Amiga path. `lock == 0` resolves to the literal `"SYS:"`,
  matching the RKRM's own documented `ZERO`-lock quirk.
  - **`DateToStr`** (`crates/volamos-core/src/dosdatestr.rs`): renders
  `struct DateTime` (`dos/datetime.h`, 26 bytes, even-byte-packed) into
  weekday/date/time strings, all four `dat_Format` styles, and
  `DTF_SUBST`'s "Today"/"Tomorrow"/"Yesterday"/weekday-name/"Future"
  substitution (comparing against `dosdate::now_as_datestamp`).
- **`dosanchor.rs`: non-wildcard directory descent, and `APF_DirChanged`
  hygiene** -- two real bugs found only once `List` could get this far:
  1. A bare, non-wildcard directory argument (`List WORK:`, no
     wildcard at all) still needs to be descendable via `APF_DODIR` in
     real AmigaDOS -- confirmed directly against the real `List`
     binary, which sets `APF_DODIR` right after a plain `MatchFirst`
     match. The non-wildcard branch previously left `AnchorMatchState::
     pattern` as `None`, which gated descent off entirely. Fixed by
     giving it the `"#?"` (match-everything) pattern and marking the
     level's single synthetic "entry" (itself) via a new `direct_self`
     flag, since it has no real parent/name decomposition to reuse the
     normal recursive-descent path's `join_amiga(parent, name)` logic
     with -- a bare volume root like `"WORK:"` has no distinct "name"
     component to strip back off. First attempt (reusing `dir_part` as
     a fake parent) broke on exactly this case (`"WORK:WORK"`,
     `ERROR_OBJECT_NOT_FOUND`); the `direct_self` flag sidesteps the
     join entirely for both the descend step and the later
     `APF_DIDDIR` pop-cascade (which now uses the popped level's own
     stored path directly, not a re-derived join).
  2. `APF_DirChanged` (RKRM `pattern-matching.md`: "cleared if the
     directory is the same as in the previous iteration") was being set
     once on descent but never cleared for subsequent same-directory
     entries, nor set on the `APF_DIDDIR` pop -- `List` uses this flag
     to decide when to print a new `"Directory ..."` header, so every
     entry got its own header/summary until this was fixed.

`List WORK:` now runs fully end-to-end against the real corpus binary,
producing correctly-formatted output:
```
$ volamos -V WORK:<vol> ~/amiga/wb314/full/C/List WORK:
Directory "WORK" on Wednesday 19-Aug-26
big.txt                    66669 ----rwed 01-Jan-78 00:00:00
deep                          Dir ----rwed 01-Jan-78 00:00:00
...
5 files - 2 directories - 141 blocks used
```
New tests: 2 (`dosdate.rs`), 14 (`dospath.rs`), 3 (`dosfs.rs`), 3
(`doslock.rs`, for `NameFromLock`), 10 (`dosdatestr.rs`), 3
(`dosanchor.rs`, for the non-wildcard-descent and `DirChanged` fixes).

**Known remaining `List` gap, not yet chased**: `List` of a
non-existent explicit path (`List WORK:nope`) prints a spurious empty
`Dir` entry instead of a clean error message, though it does still
report a nonzero exit code (20) with no crash -- `MatchFirst` correctly
returns `ERROR_OBJECT_NOT_FOUND`, but something in `List`'s own
failure-handling path still falls through to printing an entry from
unpopulated `ap_Info`. Lower priority than the working-directory case;
revisit if a future corpus binary trips on the same class of bug.

**`Copy` gap chain — implemented 2026-08-19.** Moved to the next real
corpus binary (`C:/Copy`) once `List` ran cleanly; found and fixed four
gaps in sequence:

- **`SetProtection`** (`crates/volamos-core/src/dosprotect.rs`):
  `Copy` calls this after copying a file, to replicate the source's
  protection bits onto the new copy. Scoped to just the `FIBB_WRITE`
  bit, mapped onto the host file's real writability
  (`std::fs::Permissions::set_readonly`) -- the only protection bit
  with a meaningful host-level equivalent. This is narrower than real
  AmigaDOS and one-way: `crate::doslock`'s `fill_fib` still always
  reports `fib_Protection == 0`, so the effect isn't reflected back
  through a later `Examine`/`ExNext`. Revisit (threading real
  permissions back through `fill_fib`) if a future corpus binary reads
  back what it just set.
- **`CreateDir`** (added to `crates/volamos-core/src/doslock.rs`):
  needed for `Copy ... ALL` (recursive directory copy) to create the
  destination directory tree. Reuses the existing `new_lock` machinery
  `Lock`/`DupLock`/`ParentDir` already share, resolving the parent via
  `ResolveMode::ParentMustExist` and failing with `ERROR_OBJECT_EXISTS`
  if the target already exists.
- **`SameLock`** (added to `crates/volamos-core/src/doslock.rs`):
  `LOCK_SAME`/`LOCK_SAME_VOLUME`/`LOCK_DIFFERENT` aren't defined
  anywhere in the RKRM skill's reference material (only described in
  words); their real numeric values (`0`/`1`/`-1` respectively) were
  confirmed against AmiBlitz3's public Amiga `dos.ab3`/`dos.h`
  translation on GitHub before implementing, rather than guessed --
  getting these wrong would have been a silent behavioral bug (the
  compiled guest binary compares against the real constant values, not
  our runtime's choice of them). Compares canonicalized host paths for
  `LOCK_SAME`, falling back to Amiga volume-name comparison for
  `LOCK_SAME_VOLUME`.

`Copy` now runs fully end-to-end against the real corpus binary, both
for a simple file copy and for `Copy ... ALL` (recursive directory
copy, exercising `CreateDir` + `SameLock` together):
```
$ volamos -V WORK:<vol> ~/amiga/wb314/full/C/Copy WORK:deep WORK:subdir_copy ALL
   WORK:subdir_copy   [created]
        sub (Dir)   [created]
           d.txt..copied.
```
New tests: 3 (`dosprotect.rs`), 9 (`doslock.rs`, for `CreateDir` and
`SameLock`, including one end-to-end trap-dispatch test exercising
both together). Also fixed one now-stale pre-existing test
(`dispatch::tests::unknown_call_diagnostic_names_the_function_when_table_is_known`)
that had hardcoded `CreateDir` (-120) as an example of a permanently
unregistered LVO -- switched it to `Rename` (-78), still unimplemented.

**`Delete` gap chain — implemented 2026-08-19.** Moved to the next real
corpus binary (`C:/Delete`) once `Copy` ran cleanly; found and fixed
two gaps:

- **`GetDeviceProc`/`FreeDeviceProc`** (`crates/volamos-core/src/
  dosdevproc.rs`): real `GetDeviceProc` returns a `struct DevProc`
  whose `dvp_Port` is the live `MsgPort` of the handler process
  responsible for a path -- this runtime has no such processes (see
  `crate::execlist`'s "single-threaded" message-port scaffolding), so
  before implementing this there was a real risk `Delete` would go on
  to build and send a raw `DosPacket` to that port, which this runtime
  fundamentally can't answer. Implemented the *locking* half faithfully
  instead -- `dvp_Lock`, a `SHARED_LOCK` on the path's containing
  directory, confirmed as `GetDeviceProc`'s actual role for e.g.
  `CreateDir()` internally per the RKRM's own packet documentation --
  and left `dvp_Port` `NULL`, betting that `Delete`'s actual algorithm
  (like `Copy`'s) uses the higher-level `MatchFirst`/`MatchNext`/
  `DeleteFile` functions rather than raw packets. The bet paid off:
  running it confirmed `Delete` moves straight on to `MatchFirst` and
  never touches `dvp_Port` at all.
- **`DeleteFile`** (added to `crates/volamos-core/src/doslock.rs`):
  removes a file or empty directory; fails with
  `ERROR_DIRECTORY_NOT_EMPTY` for a non-empty one. This runtime never
  marks anything delete-protected (`fill_fib` always reports
  `fib_Protection == 0`), so unlike real `DeleteFile` there's no
  `ERROR_DELETE_PROTECTED` case here.

`Delete` now runs fully end-to-end against the real corpus binary:
```
$ volamos -V WORK:<vol> ~/amiga/wb314/full/C/Delete WORK:deleteme.txt
WORK:WORK:deleteme.txt  Deleted
```
(The doubled `WORK:WORK:` in its own status line is `Delete`'s own
message construction combining `NameFromLock` of the current directory
with the already-fully-qualified argument via `AddPart` -- `AddPart`
only resets to a device root on a *leading* colon in the appended
name, not one appearing mid-string, so this is a faithful reproduction
of what real `AddPart`'s documented algorithm would also produce given
the same already-qualified argument, not a bug introduced here.)

New tests: 8 (`dosdevproc.rs`: 4 unit-level for `get_device_proc`/
`free_device_proc` plus 3 end-to-end trap-dispatch, covering the
lock-and-wrap path, the missing-path failure, and the free/unlock
effect), 5 (`doslock.rs`, for `DeleteFile`, including one end-to-end
trap-dispatch test).

**`Dir` gap chain — implemented 2026-08-19.** Moved to the next real
corpus binary (`C:/Dir`) once `Delete` ran cleanly; found and fixed
three small gaps, all in `crates/volamos-core/src/dosfile.rs`:

- **`IsInteractive`**: reads `fh_Port` directly out of the guest
  `struct FileHandle` (offset 4 -- confirmed against the real struct
  layout already implicit in this runtime's existing
  `FH_ARG1_OFFSET = 36`, since both fields are part of the same
  11-`LONG` layout). `fh_Port` is now written non-zero only for the
  lazily-created `Input()`/`Output()` default handles (conceptually a
  console, always interactive); real host files opened via `Open()`
  leave it `0`, correctly non-interactive.
- **`SetMode`**: a no-op that always succeeds -- this runtime has no
  real `CON:`/`RAW:`/`AUX:` console handler for a buffer mode to apply
  to (`Input()`/`Output()` are backed directly by host stdin/stdout).
- **`WaitForChar`**: always reports "nothing available yet" rather
  than actually blocking (or attempting a non-blocking peek at host
  stdin, which isn't portably possible without more infrastructure).
  `Dir`'s own abort-on-keypress check during a long listing treats
  that as "no key was pressed" and carries on -- the correct behavior
  for this runtime's non-interactive/piped corpus-testing use.

`Dir` now runs fully end-to-end against the real corpus binary,
producing a columnar listing:
```
$ volamos -V WORK:<vol> ~/amiga/wb314/full/C/Dir WORK:
     deep (dir)
     destdir (dir)
     ...
  big.txt     copied.txt  empty.txt   hello.txt   hello2.txt  out.txt
```
(A leading `[0 q` in the captured output is `Dir`'s own ANSI/CSI
console escape sequence, meant to be silently interpreted by a real
terminal -- not a bug, just an artifact of capturing raw stdout instead
of connecting to an ANSI-aware terminal.)

New tests: 7, all in `dosfile.rs` (2 unit-level for the
interactive/non-interactive `fh_Port` distinction, 3 end-to-end
trap-dispatch for `IsInteractive`/`SetMode`/`WaitForChar`).

**`MakeDir`/`Rename` — 2026-08-19.** `MakeDir` already worked with no
new gaps (built entirely on `CreateDir`, from the `Copy` work above).
`Rename` needed the `Rename` LVO itself (added to `doslock.rs`,
mirroring `DeleteFile`'s shape: resolve both paths, fail with
`ERROR_OBJECT_EXISTS` if the target already exists, `std::fs::rename`)
-- but that surfaced a real, more interesting bug first.

**`dospattern.rs`'s tokenized-encoding redesign**: the real Workbench
3.1.4 `Rename` binary calls `ParsePattern` on its own source-name
argument, then passes *that same buffer's pointer* straight to
`Rename()`'s `oldName` parameter -- i.e. it reuses `ParsePattern`'s
output as a plain `STRPTR` when the name has no wildcard. This
runtime's original `dospattern.rs` (see `docs/plan.md`'s Phase 3 entry)
took the RKRM's "the byte encoding ... should be considered internal"
literally and used an arbitrary length-prefixed binary serialization
(`OP_LITERAL` + byte per character, `OP_SEQ` + count header, ...) --
which meant a plain 15-character path like `"WORK:hello2.txt"` encoded
to `04 0f 00 57 00 4f ...` (an `OP_SEQ` header, then each letter
individually prefixed by an `OP_LITERAL` tag byte) instead of the
literal text. `Rename` reading that back as a C string produced
garbage, and the rename silently failed with a spurious "Object not
found".

Root-caused via a temporary `eprintln!` dump of the raw bytes at the
argument pointer (no disassembler available, same technique as the
`Version`/`fib_FileName` investigations earlier). Once diagnosed, the
fix follows directly from real `ParsePattern`'s actual, empirically
necessary property: for a pattern with **no wildcards at all**, its
tokenized output must be byte-for-byte identical to the input (plus a
`NUL` terminator). Rewrote the encoding as a literal transliteration of
the original wildcard syntax instead of an opaque serialization:
ordinary characters pass through as themselves; only the wildcard
*operators* (`?`, `#`, `~`, `%`, `(`/`|`/`)`, `[`/`]`) become single
reserved bytes in the `0x80`-`0x9f` C1 control range, which (per the
RKRM's own `paths-and-filenames.md`) can never legally appear in a real
AmigaOS path character -- so the encoding needs no length prefixes
anywhere, self-terminating on a trailing `0x00` exactly like a normal
C string. A `#`/`~` prefix's inner atom needed one subtlety: since
`parse_group`'s single-branch collapse means `~(#?.info)` parses to
`Not(Seq([...]))` with no group wrapper left in the tree, a bare `Seq`
directly under `Not`/`Repeat` has to be *re*-wrapped in synthetic group
markers on encode (nothing else besides an explicit `(...)` could have
produced a multi-atom inner for a prefix operator, so this is the only
case needing it) -- found immediately by the pattern module's own
pre-existing round-trip test, which caught the regression before it
ever reached the corpus binary.

`Rename` now runs fully end-to-end against the real corpus binary:
```
$ volamos -V WORK:<vol> ~/amiga/wb314/full/C/Rename WORK:hello2.txt WORK:renamed.txt
$ ls <vol>/renamed.txt   # hello2.txt is gone, renamed.txt has its contents
```
New tests: 5 (`doslock.rs`, for `Rename`, including one end-to-end
trap-dispatch test), 1 (`dospattern.rs`, asserting the no-wildcard
byte-identical property directly, alongside the pre-existing
`encode_decode_round_trip` test that caught the `Not(Seq(...))`
regression during the rewrite itself).

**`Protect`/`Which` — 2026-08-19.** `Protect` already worked with no
new gaps (built entirely on `SetProtection`, from the `Copy` work
above) -- confirmed it actually flips the host file's real
writability. `Which` needed five small gaps in sequence, all reachable
only once the previous one was fixed:

- **`Cli`** (`dosfile.rs`): always returns `NULL` -- this runtime execs
  a guest binary directly, with no simulated Shell process wrapping it,
  so "the caller is not part of a shell" (real `Cli()`'s own documented
  return for that case, also true for programs launched from
  Workbench) is honestly correct here, not a missing feature.
- **`FindSegment`** (`dosseg.rs`): always reports "not found" -- this
  runtime has no list of resident segments (no `AddSegment`/`Resident`
  support), so nothing can ever be found.
- **`GetFileSysTask`/`SetFileSysTask`** (`dosfile.rs`): a fixed
  non-`NULL` `MsgPort*` sentinel, now backed by real mutable state
  (`DosState::current_file_sys_task`) so `SetFileSysTask` round-trips
  correctly -- unlike `GetDeviceProc`'s `dvp_Port` (deliberately `NULL`,
  see `crate::dosdevproc`'s module docs), real callers of
  `GetFileSysTask` never expect `NULL`, so a fixed non-zero sentinel is
  the correct choice here, not `0`.
- **`VFWritef`** (registered in `dosprintf.rs`): functionally identical
  to the already-implemented `VFPrintf` (same `D1`/`D2`/`D3` signature,
  same `RawDoFmt`-based formatting) -- confirmed via the RKRM's own
  `#define VWritef(format,argv) VFWritef(Output(),(format),(argv))`
  macro documentation, mirroring `WriteStr(s) = FPuts(Output(),s)`.
  Registered onto the same handler as `VFPrintf` rather than
  duplicating it.

`Which` now runs fully end-to-end against the real corpus binary, both
for a found command and a cleanly-reported "not found":
```
$ volamos -V "C:$HOME/amiga/wb314/full/C" ~/amiga/wb314/full/C/Which Which
C:Which
$ volamos -V "C:$HOME/amiga/wb314/full/C" ~/amiga/wb314/full/C/Which Nonexistent
[exit 5, no crash]
```
New tests: 4 (`dosfile.rs`, for `Cli`/`GetFileSysTask`/
`SetFileSysTask`), 1 (`dosseg.rs`, for `FindSegment`), 1 (`dosprintf.rs`,
end-to-end for `VFWritef` reached under its own LVO name rather than
via `VFPrintf`).

**`.uaem` metadata sidecars + `SetComment`/`Filenote` — 2026-08-19.**
Simon requested this directly, referencing the FS-UAE/Amiberry/
Copperline `.uaem` sidecar convention this project's own `~/src/
amisnap` tool already implements and interoperates with. Implemented
`crates/volamos-core/src/dosmeta.rs` (`read_sidecar`/`write_sidecar`,
the one-line `HSPARWED YYYY-MM-DD HH:MM:SS.CC comment` format) with the
byte-for-byte encoding taken directly from `~/src/amisnap/src/amiga/
applyuaem.c`/`tools/amisnap_reader.py` -- an independently-built
reference already checked against real captured Copperline output --
rather than re-derived from scratch, so sidecars this runtime writes
interoperate with those tools' own readers and vice versa. Unlike
`crate::dospattern`'s tokenized encoding (a genuinely private format
nothing outside this runtime ever reads), byte-compatibility here was
the entire point.

Wired into the existing pipeline:
- `crate::doslock`'s `fill_fib` now reads a target's `.uaem` sidecar
  (if any) for `fib_Protection`/`fib_Date`/`fib_Comment`, falling back
  to this runtime's original defaults (`0`, the AmigaOS epoch, no
  comment) when none exists -- required threading a new `host_path`
  parameter through `fill_fib` and `crate::dosanchor`'s
  `write_match_result` (4 call sites total across both modules).
  Confirmed this doesn't reintroduce the host-mtime non-determinism
  `crate::doslock`'s module docs deliberately avoid: a sidecar's date
  is explicit, checked-in data, not a live filesystem timestamp.
- `crate::dosprotect`'s `SetProtection` now also writes the *full*
  8-bit mask to the sidecar (merged onto whatever was already recorded
  there, so a prior comment survives), in addition to its existing
  real-`chmod`-on-`FIBB_WRITE` effect -- closing the "one-way, doesn't
  round-trip" gap that module's own docs flagged when first
  implemented for `Copy`.
- **`SetComment`** (new, `crates/volamos-core/src/dosnote.rs`, found
  missing running the real `C:/Filenote` binary): writes a comment to
  the sidecar, merged the same way.
- **Sidecar files are hidden from every directory-listing site**
  (`crate::doslock`'s `Examine`/`ExNext`, `crate::dosanchor`'s
  `MatchFirst`/`MatchNext`) via a new `dosmeta::is_sidecar_name`
  filter -- matching real FS-UAE/Amiberry behavior (a `.uaem` is a
  host-side implementation detail of the mount, not a real Amiga
  file); caught by Simon's own follow-up request to check `List`
  against a directory containing a commented file, which surfaced the
  sidecar showing up as a spurious extra directory entry.

**A second, independent bug found via the same `Filenote` run**: its
multi-word `COMMENT "test comment from Filenote"` argument arrived at
`SetComment` as the single word `"Filenote"` -- garbage, not a crash.
Root-caused to `crate::dispatch::Runtime::new`'s command-line
construction (`config.args.join(" ")`): this runtime's own CLI splits
host argv into separate elements *before* this join, so an argv
element that itself contains spaces (the host shell's quoting already
resolved) loses that boundary once rejoined with plain spaces --
`ReadArgs`, which parses this buffer as raw AmigaDOS-syntax command-
line text exactly like a real Shell prompt, then sees several separate
unquoted tokens instead of the one argument it actually is. Fixed with
a new `quote_arg_if_needed` (`dispatch.rs`) that re-wraps any argv
element containing whitespace/`;`/`=`/`"`/`*` (or that's empty) in
AmigaDOS double-quotes, escaping embedded `"`/`*`/newline exactly per
`crate::dosargs`'s own quoted-item decoder (`*"`/`**`/`*n`) -- the
overwhelming majority of ordinary single-word arguments are left
completely unaffected.

`Filenote` now runs fully end-to-end against the real corpus binary,
and `List`/`Dir` correctly display comments while hiding the sidecar
files themselves:
```
$ volamos -V WORK:<vol> ~/amiga/wb314/full/C/Filenote WORK:hello.txt COMMENT "test comment from Filenote"
$ volamos -V WORK:<vol> ~/amiga/wb314/full/C/List WORK:
...
hello.txt                     58 ----rwed 01-Jan-78 00:00:00
: test comment from Filenote
...
```
Also fixed a now-stale pre-existing test
(`dispatch::tests::unknown_call_diagnostic_names_the_function_when_table_is_known`)
that had hardcoded `SetComment` (-180) as an example of a permanently
unregistered LVO -- switched to `SetOwner` (-996), still unimplemented
(no host concept of an Amiga uid/gid to map it onto).

New tests: 9 (`dosmeta.rs`, including one parsing a real captured
`~/src/amisnap` fixture line verbatim), 2 (`dosprotect.rs`, sidecar
write + comment-preserving merge), 3 (`dosnote.rs`, including a
comment-preserving-protection merge test), 4 (`doslock.rs`, sidecar
metadata round-trip through `Examine` + sidecar-hiding), 1
(`dosanchor.rs`, sidecar-hiding through `MatchFirst`), 5 (`dispatch.rs`,
`quote_arg_if_needed` unit tests plus an end-to-end command-line
re-quoting test).

**`.uaem` sidecar lifecycle: `Rename`/`DeleteFile` — 2026-08-19.** Simon
asked directly whether the sidecar was tied into every implemented
comment/protection call; it was for the two *setters*
(`SetProtection`/`SetComment`), but not for the two calls that move or
remove the underlying object out from under it: `DeleteFile` left an
orphaned `.uaem` behind (harmless -- already hidden from listings -- but
a permanent disk-space leak), and `Rename` didn't move the sidecar at
all, so a renamed object silently reverted to default protection/no
comment and the old sidecar became an orphan under the stale name.

Fixed both in `crates/volamos-core/src/doslock.rs`: `delete_file` now
also removes `dosmeta::sidecar_path(&host_path)` after the primary
object is gone; `rename` now also renames the sidecar (if one exists)
to the new target's own sidecar path. Both are best-effort (a sidecar
operation failure doesn't fail the whole call, since the primary
file/directory operation -- the one with real `IoErr()` semantics --
already succeeded by that point) and both are silent no-ops when there
was no sidecar to begin with.

Confirmed against the real corpus binaries in sequence -- `Filenote`
(set a comment) → `Rename` (comment follows) → `List` (still shown on
the new name) → `Delete` (sidecar cleaned up, no orphan left):
```
$ volamos -V WORK:<vol> ~/amiga/wb314/full/C/Filenote WORK:f.txt COMMENT "before rename"
$ volamos -V WORK:<vol> ~/amiga/wb314/full/C/Rename WORK:f.txt WORK:renamed.txt
$ volamos -V WORK:<vol> ~/amiga/wb314/full/C/List WORK:renamed.txt
renamed.txt                    8 ----rwed 01-Jan-78 00:00:00
: before rename
$ volamos -V WORK:<vol> ~/amiga/wb314/full/C/Delete WORK:renamed.txt
$ ls <vol>/renamed.txt*   # nothing -- no orphaned sidecar
```
New tests: 4 (`doslock.rs`: sidecar removed on delete, delete without a
sidecar still succeeds, sidecar relocated on rename, rename without a
sidecar still succeeds).

**Device list + `Info` — 2026-08-19.** Following "test info next", ran
the real `C:/Info` binary and worked through four successive gaps in
the established run→find→implement→verify loop, each its own new
module:

- `crates/volamos-core/src/dosdevlist.rs` — `LockDosList`/
  `NextDosEntry`/`FindDosEntry`/`UnLockDosList`. Only `LDF_VOLUMES`
  entries are ever materialized (this runtime has no separate device/
  assign `DosList` objects); struct `DosList` byte offsets (44 bytes
  total, `dol_misc` a 24-byte union) came from the AmiBlitz3
  `dosextens.ab3` include (RKRM prose doesn't give literal offsets),
  the same external source already used earlier this session for the
  `LOCK_SAME`-family constants. One footgun found and fixed along the
  way: the scan-start header node's `dol_Type` must be a real
  `DLT_PRIVATE` (`-1`) sentinel, not left zeroed -- a zeroed `dol_Type`
  reads as `DLT_DEVICE` (`0`) and would spuriously self-match a
  `FindDosEntry(header, NULL, LDF_DEVICES)` scan.
- `crates/volamos-core/src/dospkt.rs` — `DoPkt` (direct packet
  communication), needed because real `Info` bypasses the `Info()`
  library wrapper and sends `ACTION_DISK_INFO`/`ACTION_INFO`/
  `ACTION_IS_FILESYSTEM` packets straight to a volume's `dol_Task`.
  Answers all three for a known volume with a fixed, host-independent
  `InfoData` (100,000 512-byte blocks, `0` used) rather than querying
  real host free-space (no portable way to get that without a new
  dependency, and it would reintroduce host-state non-determinism this
  project has deliberately avoided elsewhere, e.g. `fib_Date`
  defaults). Any other packet type/unrecognized port fails cleanly
  with `ERROR_ACTION_NOT_KNOWN`, the real documented convention.
- Root-caused a non-obvious "`Object is not of required type`"
  failure (from real `PrintFault`, no crash) via a temporary debug
  trace: it wasn't `FindDosEntry` failing to match -- it was matching
  correctly, but real `Info` then rejects any `DosList` entry whose
  `dol_Task` is `NULL`, treating that as "not a live volume". Fixed by
  giving every volume entry `crate::dosfile::DEFAULT_FILE_SYS_TASK`
  (reused, doc comment extended) as a non-`NULL` sentinel `dol_Task` --
  never dereferenced, matching the existing `GetFileSysTask`/
  `GetDeviceProc` "no real handler processes" scope boundary. This in
  turn meant every volume needed a *distinct* task id (not one shared
  sentinel) so `DoPkt` could tell which volume a packet's `port`
  addressed: `DosState::volume_task_ids` + `dosdevlist::
  task_id_for_volume`/`volume_for_task_id`.
- Known cosmetic gap, documented and left as-is: real `Info`'s
  "Mounted disks" table (keyed by *device* unit, e.g. `DF0`) prints
  `Invalid/unknown` for a volume this runtime backs, since this
  runtime doesn't model device units distinct from volumes -- the
  "Volumes available" table (keyed by volume name, all `DoPkt`
  actually needs to answer) prints correctly and the command still
  exits `0`. Modeling fake per-volume device units was judged not
  worth it for a purely cosmetic gap.

Confirmed against the real corpus binary, both forms:
```
$ volamos -V WORK:<vol> ~/amiga/wb314/full/C/Info WORK:
$ volamos -V WORK:<vol> ~/amiga/wb314/full/C/Info
Mounted disks:
Unit      Size       Used       Free Full Errs   Status   Name
WORK      Invalid/unknown

Volumes available:
WORK [Mounted]
$ echo $?
0
```
New tests: 13 (`dosdevlist.rs`: 8 unit + 2 e2e; `dospkt.rs`: 3 e2e,
including the unknown-port failure case).

**`Forbid`/`Permit`; unblock `Avail` — 2026-08-19.** Ran the real
`C:/Avail` binary next; its only gap was `exec.library`'s `Forbid`
(LVO -132)/`Permit` (-138), called around its walk of exec's
memory-pool list to protect against concurrent modification.
Implemented as true no-ops in `crates/volamos-core/src/exectask.rs`
(alongside the module's other task/signal primitives): this runtime
is single-threaded and never preempts the running guest task for
anything, so there is no critical section to protect and no
simplification involved -- a no-op *is* the correct behavior here,
not an approximation of it. `AvailMem` itself was already implemented
in Phase 3 (T16), so no further gaps surfaced.

Confirmed against the real corpus binary, both plain and with an
argument:
```
$ volamos -V WORK:<vol> ~/amiga/wb314/full/C/Avail
$ volamos -V WORK:<vol> ~/amiga/wb314/full/C/Avail FLUSH
Type  Available    In-Use   Maximum   Largest
chip     977624         0    977624    977624
fast     977624         0    977624    977624
total   1955248         0   1955248    977624
$ echo $?
0
```
New tests: 1 (`exectask.rs`: `forbid_then_permit_is_a_harmless_no_op`).

**`AssignLock`; unblock `Assign` — 2026-08-19.** `Assign` with no
arguments (list current volumes/assigns/devices) already worked with
no gaps -- it's built entirely out of `LockDosList`/`NextDosEntry`/
`UnLockDosList`, already implemented for `Info`. Its primary form,
`Assign NAME: TARGET`, needed one new call: `AssignLock` (`crates/
volamos-core/src/dosassign.rs`). Scoped to `AssignLock` only, not the
other four RKRM-documented assign functions (`AssignPath`/
`AssignLate`/`AssignAdd`/`RemAssignList`) -- non-binding/late-binding
assigns and multi-assign extension are real gaps, left as honest
unhandled-trap failures for a future corpus binary that needs them,
not silently stubbed.

Implementation deliberately doesn't build a real `DosList` entry (the
way `crate::dosdevlist::lock_dos_list` does for volumes) -- it reuses
this runtime's existing `Vfs` assign model directly (two new methods,
`Vfs::set_assign`/`remove_assign`, the same representation `-a`/
`--assign` on the CLI already produces), keyed on the Amiga path
string the target lock resolved to. This means an assign made with
`AssignLock` immediately works for every other path-resolving call in
the same process (confirmed with a direct `Vfs`-level test), which is
all a corpus binary needs -- but it does *not* show up in a later
`LockDosList(LDF_ASSIGNS)` walk, since `dosdevlist` only ever
materializes `LDF_VOLUMES` entries. A real, documented gap if a future
binary needs to *enumerate* assigns it just created, not just resolve
paths through them.

Confirmed against the real corpus binary, all three forms -- create,
cancel, and the "can't turn a volume into an assign" collision case
(`ERROR_OBJECT_EXISTS`, which real `Assign` renders as its own
`"Can't cancel %s"` client-side message):
```
$ volamos -V WORK:<vol> ~/amiga/wb314/full/C/Assign FOO: WORK:libs
$ echo $?
0
$ volamos -V WORK:<vol> ~/amiga/wb314/full/C/Assign FOO:
$ echo $?
0
$ volamos -V WORK:<vol> ~/amiga/wb314/full/C/Assign WORK: WORK:libs
Can't cancel WORK
$ echo $?
20
```
New tests: 5 (`dosassign.rs`: 2 e2e -- create, volume-name collision
-- + 3 unit tests against `Vfs` directly for set/remove/resolve).

**`StrToDate`/`OpenDevice`/`CloseDevice`/`SetFileDate`; `Date`/`SetDate`
— 2026-08-19.** Worked through both commands in the established
run→find→implement→verify loop.

- `Date` (no args, print current time) already worked -- built
  entirely on the pre-existing `DateToStr`. `Date DD-MMM-YY HH:MM:SS`
  (explicit args) needed two new pieces: `StrToDate` (`crates/
  volamos-core/src/dosdatestr.rs`, alongside `DateToStr` in the same
  module since they're the two directions of the same `DateTime`
  struct) -- the inverse of `DateToStr`'s existing format/weekday
  logic, supporting all four `FORMAT_DOS`/`INT`/`USA`/`CDN` styles plus
  relative words (`Today`/`Tomorrow`/`Yesterday`/weekday names, honored
  regardless of format, per the RKRM) -- and `exec.library`
  `OpenDevice`/`CloseDevice` (`crates/volamos-core/src/exectask.rs`),
  since real `Date` unconditionally opens `timer.device` at startup.
  This runtime has no real device drivers (same "no real handler
  processes" scope boundary as `crate::dospkt`'s `DoPkt`), so every
  device fails to open with the real, documented `IOERR_OPENFAIL` code
  -- not a stub pretending success. Confirmed via a temporary local
  experiment (faking a successful open) that a real, working
  `timer.device` is a genuine prerequisite for `Date`'s explicit-args
  form beyond just these three calls (it goes on to need real `DoIO`/
  `SendIO` timer-request handling and `utility.library`'s `UMult32`),
  so real device I/O stays out of scope and `Date` with explicit
  arguments is a known, documented gap: it fails cleanly with a real,
  correctly-formatted `"***Bad args"` usage message (exit 20) rather
  than crashing, while the no-argument form is fully correct.
- `SetDate` needed one new call, `SetFileDate` (`crates/volamos-core/
  src/dossetfiledate.rs`) -- closes a gap flagged (but not implemented)
  back when `.uaem` sidecars were first added: `date` was the only
  sidecar field with a reader (`crate::doslock`'s `fill_fib`) but no
  writer until now. `SetFileDate` itself is implemented correctly and
  verified both by direct unit/e2e tests and by confirming the real
  corpus binary actually writes the right date into a `.uaem` sidecar
  in practice. The real binary end-to-end run, however, still prints
  `"SetDate failed: Object is not of required type"` afterward (exit
  20) even though the date *was* set correctly -- root-caused via
  temporary debug tracing to a real, expected `ERROR_OBJECT_WRONG_TYPE`
  from `CurrentDir()` on a `DupLock()` of the *matched object itself*
  (real `SetDate`'s own algorithm: try `CurrentDir` into whatever
  `MatchFirst` found, tolerating a `ERROR_OBJECT_WRONG_TYPE` failure
  when the target is a plain file rather than a directory) combined
  with `IoErr()` never being reset before a later check reads that
  stale value. Every individual call involved (`DupLock`/`CurrentDir`/
  `SetFileDate`/`MatchFirst`/`MatchNext`/`IoErr`) matches its own
  documented per-function contract and is independently well-tested;
  this looks like an inherent quirk of the real `SetDate` binary's own
  end-to-end logic rather than a volamos bug, though confirming that
  fully would need a real-oracle comparison (out of scope here, see
  the `ReadArgs`/`ParsePattern` real-oracle-validation memory for the
  same caveat pattern). Documented as a known, non-crashing gap rather
  than "fixed", since there is nothing locally to fix.

New tests: 18 (`dosdatestr.rs`: 11 `parse_date_string`/
`parse_time_string`/`expand_two_digit_year` unit tests + 2 e2e;
`exectask.rs`: 2 e2e for `OpenDevice`/`CloseDevice`;
`dossetfiledate.rs`: 3 e2e).

**`Wait`/`Break` — 2026-08-19.** Worked through both in the established
loop.

- `Wait`'s template is real AmigaDOS syntax this project's `ReadArgs`
  hadn't seen before: `"/N,SEC=SECS/S,MIN=MINS/S,UNTIL/K,FILE=DIR/K"`
  -- the first item has an *empty* name (just `/N`, no name before the
  slash), which is legal (an anonymous, positional-only argument, real
  syntax used by several real AmigaDOS commands). `crates/volamos-core/
  src/dosargs.rs`'s `parse_template` was rejecting this outright
  (`ERROR_BAD_TEMPLATE`) -- fixed to allow an empty name, producing a
  `TemplateArg` with no keyword synonyms (it can only ever be filled
  positionally, which `matches_keyword` already handled correctly for
  free once the empty-names vector reached it). Once that parsed, `Wait
  1` needed two more calls: `utility.library`'s `SMult32` (Wait uses it
  to convert seconds/minutes into ticks) and `dos.library`'s `Delay`.
  Implemented all four `utility.library` 32-bit math primitives
  together while at it (`SMult32`/`UMult32`/`SDivMod32`/`UDivMod32`,
  `crates/volamos-core/src/utility.rs`) -- confirmed exact register
  convention (`D0`/`D1` in, `D0` [`D0`:`D1` for div/mod] out, truncated
  32-bit results not 64-bit) against the real NDK Autodoc text rather
  than guessing. `Delay` (`crates/volamos-core/src/dosdate.rs`,
  alongside `DateStamp`) is a genuine, faithfully-implementable
  `std::thread::sleep` -- unlike the `exec.library` device-I/O
  primitives that stay unimplemented (`crate::exectask`'s `OpenDevice`/
  `CloseDevice`), `Delay`'s contract is simple and fully specified, so
  there's no scope reason to fake it. `Wait 1`/`Wait 1 SEC` both now
  really block for ~1 real second and exit `0`.
- `Break` needed one call, `MaxCli` (`crates/volamos-core/src/
  dosfile.rs`, next to the existing `Cli` handler) -- returns `0`
  (empty CLI-process table), consistent with `Cli()`'s own existing
  choice to report "not running in a shell" (this runtime never
  simulates a `CommandLineInterface`/process table at all). `Break 1`
  now correctly reports `"Process 1 does not exist"` (exit 20) instead
  of crashing.

New tests: 9 (`dosargs.rs`: 2 for the empty-name template item;
`utility.rs`: 5 for the four math primitives; `dosdate.rs`: 1 for
`Delay`; `dosfile.rs`: 1 for `MaxCli`).

**Loader: `HUNK_DREL32` support — 2026-08-19.** For a change of pace,
tried a real third-party tool instead of a `C:` command: `PhxAss`
4.40, a real Amiga macro assembler, downloaded from its actual Aminet
package (`dev/asm/PhxAss.lha`, freeware, unlike the Workbench `C:`
corpus this isn't Commodore/Hyperion-copyrighted so no vendoring
concern either way -- still not committed to the repo, same opt-in
local-file treatment). Its own executable failed to load at all:
`crates/volamos-core/src/loader.rs`'s hunk parser didn't recognize
block type `0x3F7`.

That's `HUNK_DREL32` -- despite the name suggesting a self-relative
("data-relative") fixup, confirmed via
<https://amiga-dev.wikidot.com/file-format:hunk> that the real AmigaOS
ROM loader treats it identically to `HUNK_RELOC32SHORT`: the same
*absolute* `mem[loc] += target_hunk_addr` arithmetic as
`HUNK_RELOC32`, just a more compact on-disk encoding (`uint16`
count/hunk-number/offset fields instead of `HUNK_RELOC32`'s `uint32`,
realigned to a 4-byte boundary afterward since an odd-length list
leaves the read position mid-longword). Note this correction: the
first implementation attempt assumed real PC-relative subtraction
arithmetic and a same-width-as-RELOC32 list format, both wrong --
worth remembering that "DREL" is a misleading name for what's actually
implemented, if this comes up again for `HUNK_DREL16`/`HUNK_DREL8`
(not yet needed by any corpus binary).

With that fixed, `PhxAss` now loads and actually runs real code:
`OpenLibrary`s dos.library/utility.library/three math libraries
(`mathtrans`/`mathieeedoubbas`/`mathieeedoubtrans`, all auto-created
fake handles per this runtime's existing "unknown library" fallback)
and `locale.library`, then fails cleanly the first time it makes a
real call into `locale.library` (LVO -156) -- an entire subsystem this
project has never modeled (out of the established `dos.library`/
`exec.library`/`utility.library` scope), not a crash. A reasonable
stopping point for this detour; `locale.library` support would be a
much larger, separate scope decision if ever pursued.

New tests: 1 (`loader.rs`:
`inter_hunk_drel32_applies_like_reloc32_despite_the_name`, including
the alignment-padding edge case).

**`OpenLibrary`: fail for missing disk-based libraries — 2026-08-19.**
Simon raised a real design flaw in the "vamos escape hatch" fake-library
behavior (`crates/volamos-core/src/dispatch.rs`'s `open_library_common`):
auto-creating a fake base and always succeeding was ported from vamos
verbatim, but it doesn't hold for **disk-based** libraries the way it
does for **ROM-resident** ones. `exec.library`/`dos.library`/
`utility.library` (everything this runtime actually implements) are
unconditionally present on any real Kickstart -- always-succeed is
correct there. Everything else (`locale.library`, `mathtrans.library`,
...) is loaded from `LIBS:<name>` at `OpenLibrary` time on real
AmigaOS, and only succeeds if that file is actually present on the
disk being booted; real `OpenLibrary` genuinely fails (`NULL`) for a
disk that doesn't have it. Many real programs (`PhxAss` included, per
this session's own detour) `OpenLibrary` such libraries speculatively
and gracefully disable the corresponding feature if the open fails --
that's the normal, well-supported AmigaOS idiom, not an edge case, so
always-succeeding was actively hiding it and forcing every such
program down the "library did open" code path this runtime can't
actually service.

Fixed: unknown-library `OpenLibrary` now checks whether
`LIBS:<name>` resolves on the configured `Vfs` first. Found on disk
(or a real system genuinely can't tell without loading and running
arbitrary disk library code, which this runtime doesn't implement) ->
same fake-base-then-trap-on-first-real-call behavior as before. Not
found (including "no `Vfs` configured at all", matching every other
path-based call's established convention) -> `OpenLibrary` returns
`NULL`, same as real AmigaOS with that library missing.

Confirmed against the real `PhxAss` run from the `HUNK_DREL32` fix
above: previously it hit the fake-lib trap on its first genuine
`locale.library` call; now `OpenLibrary("mathtrans.library")` and
`OpenLibrary("locale.library")` both cleanly return `NULL` (neither
file exists in the scratch test volume's `LIBS:`), `PhxAss` degrades
gracefully exactly as real AmigaOS software is designed to, and gets
substantially further -- through `ReadArgs`, `Lock`/`Examine`, and
actually opening the real `WORK:hello.asm` source file -- before
hitting its next real gap (`dos.library`'s `NameFromFH`, an honest,
specific "implement this next" pointer, not a generic fake-lib wall).

New tests: 2 (`dispatch.rs`: found-on-disk succeeds as before,
not-found-on-disk/no-`Vfs` both return `NULL`).

**Continuing the `PhxAss` run: `NameFromFH`, `CreateIORequest`/
`DeleteIORequest`, `timer.device`, real hardware exception delivery,
standard Workbench math libraries, and a `PcOutOfBounds` diagnostic —
2026-08-19.** Picked the `PhxAss` gap-chain back up (Simon: "keep going
with phxass as it's one of the more commonly used assemblers").

- `dos.library`'s `NameFromFH` (LVO -154): constructs the absolute
  Amiga path for an open file handle, same truncation/
  `ERROR_LINE_TOO_LONG` contract as the existing `NameFromLock`.
- `exec.library`'s `CreateIORequest`/`DeleteIORequest`: allocate/free a
  zeroed `IORequest`-shaped block with `mn_ReplyPort`/`mn_Length`/
  `ln_Type=NT_MESSAGE` pre-filled.
- `timer.device`: the *one* Exec device this runtime backs for real
  (`OpenDevice`/`DoIO`/`SendIO`/`WaitIO`/`CheckIO`/`AbortIO`), unlike
  every other device (no real drivers modeled, so those still fail
  `OpenDevice` with `IOERR_OPENFAIL`) -- `TR_GETSYSTIME`/`TR_SETSYSTIME`/
  `TR_ADDREQUEST` have simple, fully host-implementable semantics (wall
  clock read + real `std::thread::sleep`). `struct timerequest` = a
  32-byte `IORequest` + `struct timeval` at offset 32/36; command
  numbers confirmed against AmiBlitz3's real includes
  (`TR_ADDREQUEST=9`, `TR_GETSYSTIME=10`, `TR_SETSYSTIME=11`).
- **Real M68K hardware exception delivery** (Simon: "take it on, sounds
  like it's worth doing," after `PhxAss` hit a genuine F-line/FPU-probe
  CPU exception past `DoIO`): `Cpu::take_hardware_exception` reads the
  guest's real exception vector table (`vector*4`, `VBR=0` for our
  M68000 config) and, if the guest installed a handler, pushes a real
  `[SR,PC]` frame and jumps to it -- exactly what real hardware does for
  F-line/illegal/BKPT/`TRAP #n`, distinct from this runtime's own
  A-line library-dispatch convention. Non-obvious hardware semantic:
  for F-line/illegal/BKPT (unlike `TRAP #n`), the CPU stacks the
  *trapping* instruction's own address, not the next one -- a
  well-behaved guest handler must advance the stacked PC itself before
  `RTE`, or it re-traps forever (confirmed the hard way: an early test
  handler infinite-looped until this was accounted for). Required
  fixing a bug this uncovered: `Runtime::new`'s low-memory trap-table
  prefill covered `[0x0000, 0x1200)`, which clobbered the real vector
  table's own address range (`vector*4`, all `<= 0xC0` through `TRAP
  #15`) with the "unknown call" sentinel *before* any real handler could
  ever be seen as installed -- excluded via a new
  `EXCEPTION_VECTOR_TABLE_SIZE = 0xC0` gap.
- **Standard Workbench 3.1 math libraries** (Simon: "it's strange, phxass
  doesn't list an fpu as a required feature" / "it sounds like the maths
  libraries could be worth implementing soon"): `mathtrans.library`,
  `mathieeesingbas.library`, `mathieeesingtrans.library`,
  `mathieeedoubbas.library`, `mathieeedoubtrans.library` are disk-based
  on real hardware but ship as a *mandatory* part of every Workbench 3.1
  install (unlike a genuinely optional third-party library) -- these
  math libraries are software-only (no physical FPU required to use
  them, resolving Simon's "doesn't list an FPU" observation: `PhxAss`
  needs the math *library*, not the coprocessor). `open_library_common`
  now treats this small allowlist (`STANDARD_WORKBENCH_LIBRARIES`) like
  the ROM-resident set: always succeeds, regardless of `Vfs` state. Also
  fixed the fake-library auto-create path to write a real `struct
  Library` header (`lib_Node.ln_Type`/`lib_Version`/`lib_Revision`) at
  the base's *positive* offsets, not just the negative-offset jump
  table -- `PhxAss` reads a header field before deciding how to
  dispatch through a library, and previously got whatever garbage
  happened to sit in the next heap allocation.
- **`Cpu::run`/`StopReason::PcOutOfBounds`**: found via a genuinely
  confusing failure mode while debugging the above -- a guest bug (a
  `JSR`/`JMP` through a bad address register still not root-caused, see
  below) sent PC to a huge out-of-range address. `AddressSpace`'s
  documented "out-of-range reads return `0`" convention meant the CPU
  silently decoded an endless stream of zero-word instructions and
  walked forward (`u32` wraparound included) for *thousands* of steps
  before coincidentally landing back on a real trap-table sentinel,
  producing an error that named a plausible-looking but totally wrong
  address. `Cpu::run`'s default loop now checks `pc >= mem.len()` before
  every step and reports the real faulting address immediately instead.
  General robustness fix, not `PhxAss`-specific -- any guest bug that
  computes a bad jump target now gets a useful diagnostic.

**Still open**: with all of the above, `PhxAss` gets through Pass 1 and
Pass 2 (prints both banners, calls `DoIO` for timing twice) and then
hits `PcOutOfBounds` at `0xFFFFFFD1`. Root cause traced (via targeted,
since-removed `eprintln!` instrumentation, not committed) to a `JSR
(d16,A6)` at guest address `0x3068` where `A6` was loaded from
`+0x14` of an internal `PhxAss` object (itself reached via a
frame-relative local at `+0x15C(A5)`) and came out as the literal value
`1` instead of a real pointer -- i.e. a `PhxAss`-internal data
structure this runtime doesn't populate correctly ends up holding a
small integer where a jump target (plausibly a math-library dispatch
vtable/selector) is expected. Not yet root-caused further: doing so
without symbols likely needs either real disassembly of `PhxAss`
itself or a side-by-side ground-truth comparison against a real
Kickstart/Workbench run (e.g. via the local Amiberry MCP tooling) to
see what that field should actually contain. Left as the next gap in
this chain.

New tests: 7 (`dosfile.rs`: `NameFromFH`; `execlist.rs`:
`CreateIORequest`/`DeleteIORequest`; `exectask.rs`: `timer.device`'s
`OpenDevice`/`DoIO`/`SendIO`/`WaitIO`/`CheckIO`/`AbortIO`, 7 cases;
`dispatch.rs`: F-line trap routed through a guest handler, F-line trap
with no handler installed, standard-Workbench-library
`OpenLibrary`-always-succeeds-with-real-header; `backend.rs`:
`PcOutOfBounds` reporting).

**Real `mathtrans.library`/`mathieeedoubbas.library`/
`mathieeedoubtrans.library` implementations — 2026-08-19.** Simon: "it
sounds like the maths libraries could be worth implementing soon."
Replaced the fake-trap stand-ins for these three libraries (still opened
via the `STANDARD_WORKBENCH_LIBRARIES` allowlist above for
`mathieeesingbas.library`/`mathieeesingtrans.library`, not yet given
real implementations) with genuine, real library bases backed by actual
math semantics, following the same `register_real`/`write_library_node`
pattern `dos.library`/`exec.library`/`utility.library` already use.

- **LVO tables**: extracted from AROS's own `workbench/libs/{mathtrans,
  mathieeedoubbas,mathieeedoubtrans}/*.conf` via `tools/gen_lvos.py`
  (same uncopyrightable-facts-only extraction as the existing
  `dos.rs`/`exec.rs`/`utility.rs` tables — see the "fd/SFD metadata
  decision" section). Required two small `gen_lvos.py` fixes: these
  `.conf` files omit the `OpenLib`/`CloseLib`/`.skip 2` preamble
  `dos.conf`/`exec.conf` spell out explicitly (needed `--start-bias
  24`, already documented in the script's own module doc), and their
  register lists include `double`-sized arguments spanning two
  registers (`D0/D1`), written `/`-joined in the source — the script's
  register parser only understood a flat comma-separated list, so it
  gained support for flattening `/`-joined groups in call order,
  plus an import-pruning fix (don't emit `use ...AddressRegister`
  for a table that never uses one, to keep `cargo clippy` clean).
  Every table's LVOs were cross-checked against independently published
  values (<https://anadoxin.org/blog/amigaos-stdlib-vector-tables.html/>)
  before trusting `--start-bias 24`: `SPAtan`/`IEEEDPFlt`/`IEEEDPFieee`/
  `SPFieee` all matched exactly. (First attempt at the `--sanity` flags
  for two of the three tables used guessed-not-verified LVO values for
  entries the independent source didn't cover, causing the generated
  tests to fail immediately — a useful, cheap catch of the mistake
  before it could reach a committed file; corrected against the
  tool's own (by-then-validated) derivation instead of guessing again.)
- **`crates/volamos-core/src/mathlibs.rs`** (new module): `double`
  arguments/results pack into a register pair per each library's real
  `.conf` (`D0`/`D1` for the first, `D2`/`D3` for a second); implemented
  `IEEEDPFix`/`Flt`/`Cmp`/`Tst`/`Abs`/`Neg`/`Add`/`Sub`/`Mul`/`Div`/
  `Floor`/`Ceil` (mathieeedoubbas) and `Atan`/`Sin`/`Cos`/`Tan`/
  `Sincos`/`Sinh`/`Cosh`/`Tanh`/`Exp`/`Log`/`Pow`/`Sqrt`/`Tieee`/
  `Fieee`/`Asin`/`Acos`/`Log10` (mathieeedoubtrans) directly on Rust
  `f64`, no format-conversion risk. `mathtrans.library` predates IEEE
  double support and operates on AmigaOS's own 32-bit FFP (Fast
  Floating Point) encoding instead: 1 sign bit, 7-bit excess-64
  exponent, 24-bit normalized `[0.5,1)` mantissa fraction (confirmed via
  <https://wiki.amigaos.net/wiki/Math_Libraries>). `ffp_to_f32`/
  `f32_to_ffp` convert by re-deriving the shared bit pattern from IEEE
  single precision's own `1.mantissa * 2^exp` layout (IEEE's 24-bit
  significand -- implicit leading 1 plus 23 explicit mantissa bits --
  turns out to be *exactly* FFP's 24-bit mantissa field, just
  interpreted as a different fixed-point format, so the exponent
  translation is a plain additive bias, `stored_field = raw_exp - 62`)
  rather than a `log2`/`powi` round trip, avoiding float-precision edge
  cases at power-of-two boundaries; unit-tested both by round-trip and
  against one independently hand-derived encoding (`1.0`). FFP's 7-bit
  exponent field has real, documented less range than IEEE single's
  8-bit one -- out-of-range results saturate rather than panic/wrap.
  Every `SP*` transcendental reduces to "convert FFP in, call the `f32`
  method, convert back" once that conversion is right.
- **New base addresses**: `MATHTRANS_LIBRARY_BASE`/
  `MATHIEEEDOUBBAS_LIBRARY_BASE`/`MATHIEEEDOUBTRANS_LIBRARY_BASE`
  needed real jump-table + `struct Library` header room the original
  `[0x0000,0x1200)` reserved region didn't have spare (the existing
  four real bases already use most of the gaps between each other).
  Grew `crate::backend::TRAP_TABLE_SIZE` from `0x1200` to `0x1800`
  (three new `0x200`-byte chunks, same "prefilled with the unknown-call
  sentinel until a real header/handler overwrites its own portion"
  treatment as the rest of the region) rather than trying to
  shoehorn them into the existing gaps.
- **Verified against the real `PhxAss` run**: `OpenLibrary` for all
  three now reports `(real)` instead of `(fake, unimplemented)`, with
  real, distinct base addresses. Not a fix for the still-open
  `PcOutOfBounds` crash from the previous entry, though -- that crash
  happens before any actual math LVO is ever called (confirmed: no
  math-library call appears in the trace before it), so it's
  independent of this work, exactly as the previous entry's "root cause
  ... needs real disassembly or ground-truth comparison" already
  anticipated. Real math semantics for these libraries stands on its
  own merits (any future corpus binary doing real floating-point work
  now gets correct answers instead of an "unimplemented" trap) and was
  explicitly requested regardless of whether it moved this specific
  crash.

New tests: 15 (`lvos/mathtrans.rs`/`mathieeedoubbas.rs`/
`mathieeedoubtrans.rs`: one `known_lvos_match_amigaos` sanity test each,
generated; `mathlibs.rs`: 3 FFP conversion tests -- round-trip over a
representative value set, exact-zero, and one independently-derived
bit-pattern check).

**Real hardware ground-truth via Copperline, and `ENV:`-backed
`GetVar`/`SetVar`/`DeleteVar` — 2026-08-19.** Simon: "Do it" (root-cause
the still-open `PcOutOfBounds` crash via real hardware). Got a genuine
ground-truth comparison working: Copperline (`copperline --run`, real
Kickstart 3.1 r40.68) plus `m68k-amigaos-gdb`/the Copperline control
protocol (CCP) for scripted register/memory inspection. Confirmed
`ExecBase`, computed `PhxAss`'s real code addresses from its own hunk 0
size (contiguous within one real allocation, so entry-relative offsets
transfer directly -- volamos's loader lays hunks out contiguously too,
`crates/volamos-core/src/loader.rs`'s `load` doc already says so), and
set a real breakpoint at the exact real address matching volamos's
crash site.

**Result: `PhxAss` runs to completion cleanly on real hardware** --
"Pass 1", "Pass 2", "00 No errors.", back at the CLI prompt, no
crash at all. Confirms the bug is volamos-side, not a `PhxAss` bug or
something needing unusual real-hardware setup.

Getting there needed unwinding a real environmental obstacle first: the
`--run` warp-boot path's minimal generated `Startup-Sequence` doesn't
assign `ENV:`, and something in the booted system (Shell/CLI startup,
before `PhxAss` itself even loads) blocks on a real "Please insert
volume ENV: in any drive" Intuition requester -- reproducible, and
confirmed via `capture.screenshot`, not a guess. Dismissing it
interactively (mouse click-through via CCP's `input.mouse_to`/
`input.mouse`) proved unreliable; the practical fix was mounting a
host directory as the `ENV:` volume directly in Copperline's own config
(`[[filesys]] volume = "ENV"`), which sidesteps the requester by making
`ENV:` genuinely resolve.

That environmental fix suggested a real, previously-undiscovered
volamos gap: `dosvar.rs`'s `GetVar`/`SetVar`/`DeleteVar` explicitly
never had any `ENV:`-backed storage at all (documented as an accepted
simplification since T12/T17-era work -- "most real `C:` commands... use
plain local variables, not global ones"). Simon: "we have a few
options... simply map the ENV: volume to a directory... feels like the
better choice" (matching vamos's own convention) -- implemented exactly
that. `GVF_GLOBAL_ONLY` variables are now real files under whatever
host directory the guest's `ENV:` assign points at (via the same `Vfs`
mechanism `Open`/`Lock` already use), one file per variable, case
preserved on creation and matched case-insensitively on lookup, same as
every other `Vfs` path. `GetVar` without `GVF_LOCAL_ONLY`/
`GVF_GLOBAL_ONLY` now correctly searches local first and falls back to
global (added `GVF_LOCAL_ONLY`, previously missing entirely), matching
real `GetVar`'s documented search order; `SetVar`/`DeleteVar` still pick
one scope by `GVF_GLOBAL_ONLY` with no fallback, matching real
semantics. No `ENV:` assign configured (no `Vfs`, or one without an
`ENV:` volume) still fails cleanly with `ERROR_OBJECT_NOT_FOUND` --
same as before, no regression, and exactly what a well-behaved caller
already has to handle (Simon, correctly skeptical of the initial
hypothesis: "normally if an env var isn't found programs continue on
with their defaults").

**That skepticism was right**: re-running `PhxAss` against volamos with
a real (empty) `-V ENV:hostdir` still hits the identical crash at the
identical spot. `GetVar` returning "not found" was never going to
change `PhxAss`'s behavior whether it came from the old hardcoded path
or a real, empty directory -- same outcome either way. So `ENV:`
backing is a real, independently valuable, well-tested fix (matches
real semantics, useful for any future corpus binary reading shell/global
variables), but it does **not** explain the `PcOutOfBounds` crash.
Decided (Simon): commit the `ENV:` work now; leave the crash itself
open for a future session rather than continuing to chase it here.

New tests: 6 (`dosvar.rs`: global set/get round-trip through a real
file, global delete removes the real file, `GetVar` falls back to
global when not found locally, `GetVar` prefers local over global when
both exist, `GetVar` with `GVF_LOCAL_ONLY` does not fall back, and the
existing no-`Vfs` "global still fails cleanly" case kept/renamed to
clarify it's specifically the no-`Vfs` case).

**`PcOutOfBounds` crash root-caused and fixed: `timer.device`'s
library-style vectors — 2026-08-19.** A review of the accumulated
evidence found the root cause without any further tracing -- the crash
site's own field offset was the give-away, matching Simon's
wrongly-initialized-field hypothesis exactly. The crashing instruction
sequence (captured earlier) was:

```
0x305a  movea.l (0x15C,a5),a0   ; a0 = the timerequest (a global)
0x305e  movea.l (0x14,a0),a6    ; a6 = io_Device (offset 20!)
0x3068  jsr     (-48,a6)        ; SubTime(TimerBase)
```

Offset `0x14` = 20 = `struct IORequest.io_Device` -- the exact field
`open_device_handler` filled with the placeholder
`TIMER_DEVICE_SENTINEL: u32 = 1`. `PhxAss` was executing the
RKRM-documented idiom, verbatim from the Devices book's Timer chapter
(`TimerBase = (struct Library *)TimerIO->tr_node.io_Device;`):
timer.device doubles as a *library*, its time-arithmetic functions
(`AddTime -42`/`SubTime -48`/`CmpTime -54`/`ReadEClock -60`/
`GetSysTime -66`, past the six standard device vectors; order confirmed
against AROS's own `rom/timer/timer.conf`) called via LVOs off
`io_Device`. `jsr -48(1)` = jump to `0xFFFFFFD1` -- the reported
`PcOutOfBounds` address, matching to the byte. The purpose also
matches: `PhxAss` diffs two `TR_GETSYSTIME` readings with `SubTime` for
its "N lines in X sec" stats line -- the very line real hardware
printed right after "Pass 2", exactly where volamos crashed instead.

Fixed with the same real-base pattern as the math libraries: a new
`TIMER_DEVICE_BASE` (`0x19B0`; `TRAP_TABLE_SIZE` grown `0x1800` ->
`0x1A00` for its chunk), a real `struct Library` header with `ln_Type`
= `NT_DEVICE` (not `NT_LIBRARY` -- a device base is a `struct Device`),
all five vectors registered as real handlers (`AddTime`/`SubTime` with
proper micro carry/borrow; `CmpTime`'s documented inverted-looking
convention -- `-1` when the *first* operand is later -- confirmed
against the RKRM chapter's own worked example; `GetSysTime` sharing the
`TR_GETSYSTIME` clock via a new `host_time_secs_micro` helper;
`ReadEClock` returning the PAL rate 709379 Hz in `D0` and a
64-bit tick count derived from the same wall clock, which is correct
for the only documented use -- differences between readings), and
`OpenDevice` writing this real base into `io_Device` where the
sentinel used to go.

**Result: `PhxAss` now runs end-to-end under volamos** -- exit 0,
output identical to the real-Kickstart-3.1 ground-truth run including
the stats line, and the assembled output file is a valid hunk
executable (`moveq #0,d0; rts`) that volamos itself then loads and runs
cleanly. The full loop -- volamos runs a real assembler, which produces
a real program, which volamos runs -- closes for the first time.

New tests: 3 (`exectask.rs`: the full `OpenDevice` -> `movea.l
(0x14,a0),a6` -> `jsr -48(a6)` TimerBase idiom, byte-for-byte the
`PhxAss` shape, with `SubTime`'s borrow path and `CmpTime`'s `-1`
convention asserted; `AddTime`'s micro-carry path; `GetSysTime`/
`ReadEClock` plausibility including a 64-bit-truncation guard on
`ev_hi`).

**Configurable CPU model/FPU: `--cpu`/`--fpu` — 2026-08-19.** Simon
asked how volamos ended up defaulting to a plain M68000, and how easy
configurability would be. Answer to the first: not a deliberated
choice — Phase 1's original scaffold default, already flagged in
`backend.rs`'s own doc comment as "later stages can expose a way to
pick a different `CpuType` if that's ever needed." The `m68k` crate
already carries everything needed (`CpuType::{M68000..M68060,
SCC68070}` via `set_cpu_type`, plus a public `fpu_present: bool`), so
this was genuinely small: `M68kCpu::new()` (still the M68000/no-FPU
default every existing test relies on) now delegates to a new
`M68kCpu::with_config(cpu_type, fpu_present)`; the CLI gained `--cpu
MODEL` (parses all eleven real models) and `--fpu`/`--no-fpu`
(default: no FPU), threaded through both the top-level `Runtime` and
`run_nested_program` (`System()`/`Execute()` reuses the parent run's
CPU config, same convention as `--stack`).

One real fact surfaced while implementing this, confirmed empirically
rather than assumed: the `m68k` crate models pre-68020 CPUs as having
no coprocessor interface *at all* (`has_coproc_interface =
!cpu.is_pre_68020` in its own decode logic) -- so `fpu_present` is a
no-op below `--cpu 68020`; F-line always traps regardless, matching
real 68000/68010 hardware. This is also why the F-line hardware
exception delivery work earlier in this project's history (the real
`Cpu::take_hardware_exception` plumbing, exercised by `PhxAss`'s own
FPU probe) was correct without ever having to think about
`fpu_present` explicitly -- volamos's hardcoded `CpuType::M68000`
always took that path regardless of the field's (previously untouched,
crate-default-`true`) value. Verified with three new unit tests
constructing the exact same coprocessor-ID-1 F-line opcode word across
`(M68000, fpu=true)`, `(M68020, fpu=false)`, and `(M68020, fpu=true)`
-- the first two trap, the third doesn't.

New tests: 9 (`backend.rs`: the three `with_config` FPU-trap-boundary
cases above; `main.rs`: default is 68000/no-FPU, `--cpu` parses every
documented model, unknown model is a clean error, missing value is a
clean error, `--fpu` sets it, last-flag-wins for `--fpu`/`--no-fpu`).

**First real `C:` command run against the new `--cpu`/`--fpu` flags:
`AttnFlags`, `CacheControl`, `Supervisor` — 2026-08-19.** Simon: "that
gives an obvious command to test next, the cpu command" -- the real
Workbench 3.1.4 `C:CPU` (`~/amiga/wb314/full/C/CPU`, the same
established empirical corpus disk), which reports/sets processor and
cache state and is the most direct real-binary exercise of the CPU/FPU
configurability just added. Three gaps found and fixed in the same
"run -> gap -> implement -> verify" loop this project already follows,
each confirmed against the real binary's actual printed output, not
just "it doesn't crash":

- **`ExecBase.AttnFlags`** (new `EXEC_BASE_ATTNFLAGS_OFFSET = 296`,
  same field-by-field NDK derivation as `EXEC_BASE_LIBLIST_OFFSET`):
  the real, documented way guest code detects the installed CPU/FPU
  (`AFF_68010`/`AFF_68020`/`AFF_68030`/`AFF_68040`/`AFF_68881`/
  `AFF_68882`/`AFF_FPU40`/`AFF_68060`, bit positions confirmed against
  a primary NDK `execbase.h` source, not guessed) -- there's no
  library call for this, `AttnFlags` itself *is* the interface. New
  `StartConfig.attn_flags: u16` field (defaults to `0`, i.e. unchanged
  behavior for every existing caller); the CLI's new `attn_flags_for`
  computes it cumulatively from `--cpu`/`--fpu` (each model's bit is
  documented as "also set for" every later model, e.g. a real 68040
  reports `AFF_68010`/`AFF_68020`/`AFF_68030`/`AFF_68040` together).
  Verified directly against the real command's own report format
  (`"System: 68030 68882 ..."`, `"System: 68040 68040/060-FPU ..."`)
  across every `--cpu` value -- exact match to the documented example
  shape.
- **`exec.library`'s `CacheControl`** (LVO -648, `crate::execmem`):
  `D0`/`D1` = `cacheBits`/`cacheMask`, `D0` returns the *previous*
  `CACRF_*` state; `cacheMask == 0` is a pure query. This runtime
  doesn't model a real cache, so it's pure bookkeeping -- the bits
  live in guest memory at a new `CACHE_BITS_ADDR = 0x00C0` (the first
  4 bytes of the "unused headroom" the reserved-region memory map
  already documented), single source of truth, no host-side mirror,
  same convention `crate::exectask` established for task/signal state.
  Seeded to an "everything enabled" default (`CACRF_EnableI`/`IBE`/
  `EnableD`/`DBE`/`EnableE`/`CopyBack`/`WriteAllocate`, bit values also
  confirmed against a primary source) at `Runtime::new` time.
- **`exec.library`'s `Supervisor`** (LVO -30, `crate::execfmt`, next to
  `RawDoFmt`'s existing "step the CPU mid-handler" `PutChProc`
  machinery, for the same underlying reason): runs a guest routine
  synchronously and returns its `D0`. This runtime has no user/
  supervisor privilege distinction to elevate, so it reduces to "run
  the routine for real" -- but the *first* implementation attempt
  pushed a plain `RTS`-style return address, and the real `CPU`
  command's own routine (which wraps its direct, privileged `CACR`
  `movec` access in `Supervisor` even though `CacheControl` already
  answers the query -- defensive real-world code) promptly executed a
  bare `rte` against that, sending the program counter straight off
  the end of guest memory (caught immediately and clearly by this
  session's own `PcOutOfBounds` diagnostic, doing exactly the job it
  was built for). Root cause: real `Supervisor`'s documented contract
  is that the routine **must terminate with `RTE`, not `RTS`** --
  fixed by pushing a real 6-byte exception-style stack frame (`SR`
  then `PC` = `EXIT_STUB_ADDR`, matching every other real 68000
  exception this runtime delivers) instead.

**Result**: every `--cpu`/`--fpu` combination (68000 through 68060,
with and without FPU) now runs the real `CPU` command to a clean exit
0, each reporting the real, correctly-formatted "System: ..." line for
that configuration -- the intended end-to-end validation of the
CPU/FPU configurability work.

New tests: 17 (`execmem.rs`: `CacheControl` query-only leaves state
unchanged, only-masked-bits set, query-then-set round-trip;
`execfmt.rs`: `Supervisor` runs the routine and returns `D0` via `RTE`,
preserves registers the routine didn't touch, a routine that never
`RTE`s is a clean error not a hang; `main.rs`: 11 `attn_flags_for`
cases, independently computed against the verified bit positions,
covering every `CpuType` and the FPU-model-specific bit choice
(`AFF_68881`/`AFF_68882` vs. `AFF_FPU40` vs. no bit at all for
`M68EC040`/`SCC68070`)).

**`Sort`/`Search`/`Join` — memory pools and a real `MatchFirst`/
`MatchNext` `IoErr()` bug — 2026-08-19.** Simon: "test sort, search and
join next" -- three more real Workbench 3.1.4 `C:` binaries from the
established empirical corpus. Two gaps found and fixed:

- **`exec.library`'s `CreatePool`/`DeletePool`/`AllocPooled`/
  `FreePooled`** (`crate::execmem`, LVOs -696/-702/-708/-714): `Sort`
  opens one unconditionally at startup (a real, common AmigaOS memory-
  management idiom -- allocate many same-lifetime items via a pool,
  `DeletePool` once instead of freeing each individually). This
  runtime's flat model has no puddle/threshold machinery to actually
  need, so `AllocPooled` is just a direct [`GuestHeap`] allocation
  (same size-rounding and `MEMF_CLEAR` handling as `AllocMem`, reading
  `requirements` back out of a small pool-header block `CreatePool`
  allocates, since `AllocPooled` itself takes no flags argument) and
  `FreePooled` is `FreeMem`'s same loud-failure-on-size-mismatch check.
  **Known, accepted simplification**: `DeletePool` only frees the
  header, not any still-outstanding `AllocPooled` blocks (this runtime
  doesn't track pool membership) -- a real leak within one process run,
  but harmless for a single CLI invocation that exits right after.
- **`MatchFirst`/`MatchNext` never set `IoErr()` on failure** -- only
  `D0` (`crate::dosanchor`). Both real functions *also* leave the same
  code in the global `IoErr()`, and `Sort`'s own source checks
  `IoErr() != ERROR_NO_MORE_ENTRIES` after a failing `MatchNext` rather
  than comparing `D0` directly -- a real, common AmigaDOS idiom (`D0`'s
  raw return value and `IoErr()`'s code are conventionally
  interchangeable for calls that document both). With `IoErr()` left
  stale from an earlier, unrelated call, that check read the wrong
  code and printed a bogus `PrintFault` ("Object is not of required
  type") for what should have been silent, successful loop
  termination -- `Sort` never actually wrote its output file as a
  result. This is the *same* stale-`IoErr()` failure shape the
  `Date`/`SetDate` investigation (see that entry above) first flagged
  as a debugging trap -- except this time genuinely a volamos bug, not
  a red herring, a useful reminder that the lesson cuts both ways.

**Result**: `Sort` now sorts and writes real output (verified against
its actual stdout, not just "didn't crash": `WORK:input.txt` ->
alphabetized `WORK:output.txt`); `Search` finds and reports the correct
line and number; `Join` concatenates files correctly. All three exit 0
with no unhandled calls.

New tests: 4 (`execmem.rs`: full `CreatePool`/`AllocPooled`/write/
`FreePooled`/`DeletePool` round trip proving the block is real,
writable guest memory; `AllocPooled(0)` returns `NULL`; `FreePooled`
size mismatch is a loud error, same as `FreeMem`'s; `dosanchor.rs`: an
end-to-end trap-dispatch test proving `IoErr()` after an exhausted
`MatchNext` reports `ERROR_NO_MORE_ENTRIES`, matching `D0`).

## Phase 4 — parity pass (three-oracle harness)

Scope: a test harness running the same fixture corpus against (1) this
runtime, (2) vamos, (3) Copperline `--run` with a real Kickstart, and
diffing normalised output. Fixture parity via AmiBake's
one-build-many-formats output (same tree as host directory for the HLE
pair, as HDF for the real-ROM column). Normalisations already agreed:
pin one Kickstart version as baseline — **Simon has set the target
compatibility level for the first stage: Kickstart/Workbench 3.1**
(2026-08-18), so the Phase 4 oracle baseline is KS 3.1, not a later
ROM revision. This also bounds which OS features are in-scope earlier
than Phase 4 would otherwise force a decision on (e.g. it argues
against depending on post-3.1 dos.library/exec.library additions
without a compatibility note). capture the Amiga return code,
freeze/fix virtual time so DateStamps compare equal (T11's fixed
DateStamp anticipates this), align stack sizes across runners. CI:
HLE pair (volamos vs vamos) runs on both ubuntu and macos hosted
runners; the real-Kickstart column is gated behind an opt-in
`REAL_ROM_B64`-style secret so forks/PRs skip it. Key risks: this
phase depends on three external tools this repo doesn't control
(vamos/amitools — GPLv2, fine as a test-time tool dependency, nothing
links it; AmiBake; Copperline) — availability, installation method,
and version pinning need answers before the phase starts (see
CLARIFYING QUESTIONS); and oracle inheritance — disagreements resolve
toward the real-Kickstart column, never toward vamos.

## Phase 5 — JIT enablement

Scope: flip the `m68k` crate's Cranelift feature (`features = ["jit"]`)
— JIT lives inside the crate's own `run_batch()`, so no new design work
here beyond plumbing: `M68kCpu` (backend.rs) gains a batch-run path
behind a cargo feature, and `Runtime::run`'s loop uses it when enabled.
The interpreter remains the correctness reference; CI runs the Phase 4
corpus in both modes and diffs. Known divergence risks (self-modifying
code, precise exception timing) are the m68k crate's problem to solve,
ours only to detect. Precondition worth rechecking at phase start:
whether 0.10.x's JIT feature still has the same API shape, given the
crate's release cadence.

## Phase 6 — static Linux container image

Scope: `x86_64-unknown-linux-musl` (and likely aarch64) static builds
of the `volamos` bin, packaged `FROM scratch` or distroless;
Dockerfile + CI job publishing on tags. Validation is behavioural, not
just "it starts": run a real cross-compile job (an Amiga compiler from
the corpus building a program) inside the container. Small risks:
musl vs glibc differences in filesystem/locale behaviour surfacing in
the VFS case-insensitivity code, and keeping image size honest (static
binary + fixtures only).

## Future work: interactive shell mode (vamos's `-x` precedent) — 2026-08-19

Raised by Simon, pointing at vamos's own docs (amitools,
`docs/vamos.md#33-run-a-shell`): vamos can run a real Shell-Seg binary
interactively rather than just one program to completion -- `vamos -x
Shell-Seg` boots a genuine AmigaDOS Shell inside the emulator, which
then reads `S:Vamos-Startup` (if present) for its own startup
sequence and drops into an interactive `0.SYS:>`-style prompt for
further commands.

Not scoped into any phase yet -- volamos's `Runtime` is currently
built around "load one program, run it to completion, exit" (see
`crate::dispatch::Runtime::run`'s doc comment: "Returns the guest's
exit code ... on success"). An analogous `--shell`/`-x` mode would
need: (1) an interactive host<->guest I/O loop (this runtime's
`Input()`/`Output()` are currently backed by fixed `out: &mut dyn
Write` sinks per `run()` call, not a live terminal), (2) `System()`/
`Execute()` support for the Shell to invoke subsequent commands as
nested guest processes (already flagged as a gap in the T15-T22
verification notes -- `crate::dosseg`'s `system_runner` callback
exists but has no real "run a nested guest program" implementation
wired up yet), and (3) a real `C:/Shell` (or `Shell-Seg`) binary from
the same Workbench 3.1.4 corpus already in use for the C: command
testing this session has been doing. Worth revisiting once the
empirical C: command corpus (this session's ongoing work) covers
enough of `dos.library`/`exec.library` that Shell's own startup
sequence has a reasonable chance of running without hitting a wall of
gaps immediately.

## `AmiSnap` real-project run: `ExecBase.ThisTask` + `struct Process`/`pr_CLI` gap — 2026-08-19

Simon asked to run his own real AmigaOS project, `~/src/amisnap`
(built with `libnix`), through volamos as the next empirical test
after the `C:` command corpus. First attempt hit `exec.library`'s
`WaitPort` as the *very first* library call in the program, before
any `OpenLibrary`/`FindTask`, with `A0` pointing at the implausibly
low address `0x0000005c`.

Root cause traced via the `libnix` skill (confirming the universal
libnix/SAS-C Workbench-vs-CLI startup idiom: check `pr_CLI`, and only
if `NULL` -- a real Workbench launch -- `WaitPort(&pr_MsgPort)` for
the `WBStartup` message) plus a primary NDK source fetch
(`dos/dosextens.h`) for exact `struct Process`/`struct
CommandLineInterface` field layouts:

- `ExecBase.ThisTask` (offset 276) was never written by
  `Runtime::new` -- guest code that reads it inline (not via
  `FindTask()`) got `0`.
- The fake "current task" volamos builds was only `sizeof(struct
  Task)` (92 bytes), with no `pr_MsgPort`/`pr_CLI` fields at all.
- `0x5c` = 92 decimal = `pr_MsgPort`'s real offset within `struct
  Process` -- exactly what you get computing `NULL + pr_MsgPort`,
  confirming the guest read `ExecBase->ThisTask` (got `0`) then
  offset from it.

Fix (`crates/volamos-core/src/exectask.rs`,
`crates/volamos-core/src/dispatch.rs`,
`crates/volamos-core/src/dosfile.rs`):

- `create_current_task` now allocates a full `PROCESS_STRUCT_SIZE`
  (230-byte) `struct Process`, not just `TASK_STRUCT_SIZE`, and
  initializes the embedded `pr_MsgPort` (offset 92) as a real, valid,
  empty `MsgPort` (reusing `execlist`'s `init_msg_port_fields`,
  factored out of `CreateMsgPort`'s handler for this) and `pr_CLI`
  (offset 172) as a `BPTR` to a real, heap-allocated, zeroed `struct
  CommandLineInterface` (`CLI_STRUCT_SIZE` = 64 bytes) -- non-`NULL`,
  matching this runtime's CLI-style direct-execution model (never a
  Workbench launch).
- `dispatch.rs` gained `EXEC_BASE_THISTASK_OFFSET` (276, derived
  field-by-field like the existing `EXEC_BASE_ATTNFLAGS_OFFSET`/
  `EXEC_BASE_LIBLIST_OFFSET`) and now writes the real task address
  there in `Runtime::new`, right after `create_current_task`.
- `dosfile.rs`'s `Cli()` handler now reads and returns `pr_CLI`
  instead of hardcoding `0` -- its old doc comment's rationale ("this
  runtime execs a guest binary directly ... honestly reporting 'not
  part of a shell'") is exactly the bug: running a binary through
  this runtime *is* the CLI-launch case, not the Workbench case.

Verified: `AmiSnap` no longer touches `WaitPort` at all -- it now
runs well past process startup and hits a new, unrelated gap
(`unhandled library call: opcode 0xa000` -- an ambiguous ROM-vector
call at a fake-library address shared by several auto-created fake
libraries, ~`mathieeedoubbas.library`/`mathtrans.library`/etc.,
consistent with `AmiSnap`'s use of AmiSSL/floating-point code paths).
Full `cargo test --all` (485 passed), `cargo clippy --all-targets`,
`cargo fmt --all` clean. New unit tests: `pr_CLI` non-`NULL` and
`pr_MsgPort` a valid empty `MsgPort` after `create_current_task`;
`ExecBase.ThisTask` matches the real task address; `Cli()` returns
that same value via dispatch (existing `end_to_end_cli_returns_null`
test flipped to `end_to_end_cli_returns_non_null` since the old
`NULL` behavior was the bug).

The opcode-`0xa000` gap is a distinct, unrelated investigation, not
yet started.

## `AmiSnap` continued: `exec.library`'s `Alert` — 2026-08-19

Follow-on to the `ThisTask`/`pr_CLI` fix above. The opcode-`0xa000`
gap's "candidates" diagnostic listed several plausible-looking guesses
(math libraries, `AmiSSL`'s master library) -- **Simon corrected this:
`amisslmaster.library` is opened conditionally and volamos never even
attempts it, so it can't be the cause.** The real answer was in the
same candidate list: `PC - EXEC_LIBRARY_BASE == -108` exactly matches
`exec.library`'s `Alert` LVO, confirming the guest genuinely called
`Alert()` (not a math/SSL call at all -- the diagnostic just lists
every registered base's offset from `PC`, most of which are noise).

Implemented `Alert` (`crates/volamos-core/src/exectask.rs`,
`alert_handler`): `D7` = `alertNum` (per the existing, already-
verified `EXEC_LVOS` entry). `AT_DeadEnd` (bit 31, `0x80000000`,
verified against a primary NDK `exec/alerts.h`) decides the behavior:
clear (recoverable) logs via the normal `--verbose` `CallInfo`
mechanism and returns to the caller, matching real `Alert()`'s
documented "flashes and returns" case (this runtime has no Guru
Meditation display to show); set (dead-end) fails loudly with
`DispatchError::HandlerFailed` instead of pretending execution can
safely continue, since the guest itself declared system integrity
can't be guaranteed.

Verified: `AmiSnap` run with no arguments now runs to completion (exit
code 20, a real recoverable alert logged along the way) instead of
crashing -- no more "unhandled library call" at all for this binary.
Full `cargo test --all` (487 passed), `cargo clippy --all-targets`,
`cargo fmt --all` clean. New tests: a recoverable alert returns to the
caller (proven by a following instruction actually executing); a
dead-end alert fails with the expected `HandlerFailed` details.

Also added, per Simon's request: `Alert` now unconditionally
`eprintln!`s a decoded diagnostic (`AT_DeadEnd`/`AT_Recovery`,
`SubSysId`/`GeneralError`/`SpecificError` per `<exec/alerts.h>`'s
documented bit layout) straight to stderr, not gated behind
`--verbose`/`--snoop` like every other handler -- a real Guru
Meditation is never silent on real hardware, and a *recoverable*
alert in particular would otherwise vanish the instant the guest
continues past it (there's no later error for anything to surface it
through).

**Follow-up investigation, same session:** tried `AmiSnap --help`
(invented, not a real AmiSnap flag) and `AmiSnap ?` (the real
`RDA_ExtHelp` convention, confirmed against AmiSnap's own
`ReadArgs()`/`RDA_ExtHelp` usage) -- both printed nothing and exited
20. First guess (a `libnix` buffered-stdio flush bug) was wrong.
`dosargs.rs`'s own module docs already document `?`-extended-help as
a deliberate, out-of-scope gap (interactive-only, needs a real
console), so that alone wasn't the explanation either. The decoded
`Alert` diagnostic (added above) revealed the real cause immediately:
every invocation logged the exact same alert, `AG_IOError|AO_CIARsrc`
(`0x00068020`), regardless of arguments -- meaning something in
process startup, before `argv` is even parsed, was failing
identically every time.

Traced (via `m68k-amigaos-objdump`/`ar x` on the actual toolchain's
`libnix.a`, not just the public `adtools/libnix` GitHub source, which
turned out to differ) to `__cpucheck.o`: this toolchain's bundled
`libnix` startup calls `Alert()` directly (not `__request()`+`exit()`
like the current public source) when the running CPU doesn't meet the
binary's compiled-in floor. AmiSnap's own `Makefile` compiles with
`-m68020` (its documented target floor, `docs/proposal.md`'s
"Toolchain and testing"), but it was run under volamos's *default*
`--cpu 68000` -- not a volamos bug at all, a test-setup mismatch.
`--cpu 68020` makes the `Alert` disappear entirely and the run gets
substantially further, to a new, genuine, not-yet-implemented gap:
`PC - EXEC_LIBRARY_BASE == -558` exactly matches `exec.library`'s
`InitSemaphore`. Not yet investigated.

**Lesson for future gap-chasing**: when a real binary's early failure
looks argument-independent, suspect process-startup/environment
mismatch (CPU/FPU floor, missing assigns, wrong stack size) before
assuming a runtime bug -- and check the *actual* linked toolchain's
object code, not just a same-named upstream GitHub source, since
vendored forks can differ (confirmed here: this `amiga-gcc`
distribution's `__cpucheck.o` diverges from `adtools/libnix`
master's `__cpucheck.c`).

## `AmiSnap` continued: `InitSemaphore`/`ObtainSemaphore`/`ReleaseSemaphore`/`AttemptSemaphore`, `GetProgramName` -- 2026-08-19

With `--cpu 68020` clearing the false-alarm `Alert`, the run advanced
to two more real gaps in sequence, each implemented and re-verified
in turn (same "find gap -> implement -> verify -> keep going" loop):

1. **`exec.library`'s `SignalSemaphore` API** (new module
   `crates/volamos-core/src/execsem.rs`): `InitSemaphore`/
   `ObtainSemaphore`/`ReleaseSemaphore`/`AttemptSemaphore`. Struct
   layout and the nesting/ownership algorithm (`ss_QueueCount`
   incremented speculatively, `== 0` means "got it uncontended",
   `ss_Owner == ThisTask` means "recursive nest") traced against
   AROS's `rom/exec/semaphores.c`/`obtainsemaphore.c`/
   `releasesemaphore.c`/`attemptsemaphore.c`, since the NDK header
   documents the struct fields but not the algorithm. Design: this
   runtime only ever has one task, so the real "some other task holds
   it, block" branch can never legitimately fire -- treated as a loud
   `HandlerFailed` (uninitialized/corrupt semaphore) for
   `ObtainSemaphore`/`ReleaseSemaphore`, but as a faithful `FALSE`
   return for `AttemptSemaphore`, whose whole contract is "never
   blocks, tells you whether it worked". The waiter-queue machinery
   (`ss_WaitQueue`, shared-vs-exclusive locks,
   `ObtainSemaphoreShared`/`AttemptSemaphoreShared`) is consequently
   unimplemented -- never reachable here.
2. **`dos.library`'s `GetProgramName`**: copies `pr_CLI`'s
   `cli_CommandName` (a `BSTR`) into the caller's buffer, truncating
   with `ERROR_LINE_TOO_LONG` if it doesn't fit -- traced against
   AROS's `rom/dos/getprogramname.c` for the exact truncation/error
   contract. Needed populating `cli_CommandName` for the first time
   (previously always `NULL`/empty since `create_current_task`'s CLI
   struct was all-zeroed): `StartConfig` gained a `program_name`
   field, threaded from `main.rs`'s new `program_name_from_path`
   helper (the host path's file name, matching how a real Shell
   records just the command as typed, not a full path) through both
   the top-level and nested (`System()`/`Execute`) run paths.

Verified: both gaps are gone from the real `AmiSnap` binary (`--cpu
68020`), which now advances further still. Full `cargo test --all`
(494 passed), `cargo clippy --all-targets`, `cargo fmt --all` clean.

**Next gap, not yet implemented**: `exec.library`'s `Allocate` (LVO
-186) -- the raw free-list `struct MemHeader`/`struct MemChunk`
primitive `AllocMem` et al. are themselves built on. This is a bigger
one: `execmem.rs`'s own module docs explicitly deferred real
`MemHeader`/`MemChunk` emulation ("start flat, add emulation only
when a corpus binary trips on it," Phase 3 scope) in favor of a flat
`GuestHeap`-backed model with no guest-visible chunk chain -- and this
is that trip. Needs a design decision before implementing (a real,
walkable `MemHeader`/`MemChunk` chain vs. some other faithful-enough
approximation), not just a mechanical LVO fill-in like the two above.

## `AmiSnap` continued: `exec.library`'s `Allocate`/`Deallocate` -- 2026-08-19

Resolved the design question flagged above without reopening
`execmem.rs`'s flat-`AllocMem` decision at all: `Allocate`'s own
NDK/AROS-documented `EXAMPLE` shows the intended usage is a
caller-built **private** pool (`AllocMem` one big block, then
hand-initialize a `MemHeader` pointing at one `MemChunk` spanning it,
suballocate with `Allocate`/`Deallocate` directly) -- neither function
ever needs to touch this runtime's own `GuestHeap` at all, they just
operate on whatever chunk chain already exists at the guest
`MemHeader*` address in `A0`. New module
`crates/volamos-core/src/execchunk.rs`, fully independent of
`execmem.rs`.

Algorithm (NDK headers document the struct layout, not the algorithm
-- traced against general Amiga systems-programming references and
AROS's `Allocate()` doc/`EXAMPLE`): `mh_First` chains address-ordered
`MemChunk`s; `Allocate` walks first-fit, taking bytes off the *front*
of the first chunk big enough (shrink in place, or unlink entirely on
an exact fit); `Deallocate` finds the address-ordered insertion point
and coalesces with an adjacent predecessor and/or successor chunk,
covering the classic "free the middle of three, then free both
neighbors" triple-merge case.

Verified: **`AmiSnap` printed real guest output for the first time**
(its own `$VER:` banner, `AmiSnap 0.1 (12.08.2026)`) before hitting a
new gap. Full `cargo test --all` (500 passed), `cargo clippy
--all-targets`, `cargo fmt --all` clean.

**Next gap, not yet implemented**: `dos.library`'s `AllocDosObject`
(LVO -228) -- this is the exact call the earlier `?`/`RDA_ExtHelp`
investigation already found in AmiSnap's own source
(`AllocDosObject(DOS_RDARGS, NULL)`, building the `struct RDArgs` its
`ReadArgs()` call needs), so implementing it should unblock argument
parsing and get much closer to `AmiSnap` actually running its verbs.

## `AmiSnap` continued: `dos.library`'s `AllocDosObject`/`FreeDosObject` -- 2026-08-19

Implemented `DOS_RDARGS` only (in `dosfile.rs`, alongside `Cli`/
`GetProgramName`) -- traced against AROS's `rom/dos/
allocdosobject.c` since the NDK autodoc doesn't spell out per-type
initial contents: `DOS_RDARGS` is just `AllocVec(sizeof(struct
RDArgs), MEMF_CLEAR)`, a plain zeroed 32-byte block, no tag
processing at all for this type. The other four documented types
(`DOS_FILEHANDLE`/`DOS_EXALLCONTROL`/`DOS_FIB`/`DOS_STDPKT`/
`DOS_CLI`) fail loudly instead of returning a same-shaped-but-
non-functional block -- `DOS_FILEHANDLE`/`DOS_CLI` in particular would
need real integration with this runtime's own `FileHandle`/`pr_CLI`
bookkeeping to be genuinely usable, which is a bigger lift than this
gap needed. `FreeDosObject` mirrors it, `NULL`-safe like every other
free-half-of-a-pair in this runtime.

**Result: `AmiSnap` now runs to completion with zero unhandled
library calls at all**, for both a no-args invocation (prints its
own real, correct usage/template error, `RETURN_ERROR` = exit 10 --
exactly matching real AmigaOS behavior) and a real verb + `REPO=`
invocation (also a real, correctly-formatted "bad arguments" message
-- though *why* a syntactically-plausible `LIST REPO=SYS:tmp`
invocation still fails `ReadArgs()` parsing is a separate, distinct
question, likely related to the pre-existing "ReadArgs/ParsePattern
need real-oracle validation" gap this project already tracks, not a
new gap discovered this session -- not investigated further here).
Full `cargo test --all` (503 passed), `cargo clippy --all-targets`,
`cargo fmt --all` clean.

This closes out this session's `AmiSnap` gap-chasing chain (`WaitPort`/
`ExecBase.ThisTask`/`pr_CLI` -> `Alert` -> `InitSemaphore` family ->
`GetProgramName` -> `Allocate`/`Deallocate` -> `AllocDosObject`/
`FreeDosObject`), each found by running the real binary, diagnosed via
its own `UnknownCall` candidate-offset diagnostic, and traced against
a primary source (NDK headers and/or AROS) before implementing.

## vamos coverage gap audit + `utility.library`'s `AllocateTagItems`/`FreeTagItems` -- 2026-08-19

Simon shared a summary of which library/device calls the reference
emulator vamos (amitools) implements, as a signal of what real corpus
binaries commonly lean on. Cross-checked every function it names
against volamos's current registered handlers (`grep`-verified against
every `reg!`/`register_by_name` call site and the `lvos/*.rs` tables).
Full findings and a phased plan saved for reuse; short version:
everything vamos lists for `exec.library`/`dos.library`/`timer.device`
and most of `utility.library` is already covered. Real gaps, roughly
by size: `utility.library`'s `AllocateTagItems`/`FreeTagItems` and a
whole new `mathffp.library` (cheap -- LVO table entries already exist
or the pattern is well-established); the rest of the `SignalSemaphore`
family (`FindSemaphore`/`AddSemaphore`/`RemSemaphore`/
`ObtainSemaphoreList`/`ReleaseSemaphoreList`, needing a public
`SysBase`-level semaphore list analogous to the existing `LibList`)
and `dos.library`'s `RunCommand` (moderate); `locale.library` and an
`intuition.library` stub (bigger -- brand new library bases). Deliberately
excluded: `exec.library`'s `MakeLibrary`/`SetFunction`, which would need
a real architectural extension (a jump-table slot that means "call back
into guest code," which nothing in this runtime does today) rather than
a mechanical LVO fill-in.

First implemented: `AllocateTagItems`/`FreeTagItems` (LVO -66/-78,
`crates/volamos-core/src/utility.rs`, alongside the existing
`FindTagItem`/`GetTagData`/`NextTagItem`). Traced against AROS's
`rom/utility/allocatetagitems.c`/`freetagitems.c` since the NDK autodoc
doesn't spell out the exact underlying allocation: `AllocateTagItems`
is `AllocMem(numTags * sizeof(TagItem), MEMF_CLEAR)` (`sizeof(TagItem)`
already matches this module's existing `TAG_ITEM_SIZE` constant, 8);
`FreeTagItems` takes no explicit count, so it recovers the array's
size by walking to `TAG_DONE` with the same `next_tag_item_impl`
traversal every other handler in this module already shares, then
frees via `GuestHeap`. Both follow `crate::execmem`'s established
conventions (`AllocMem(0, ...)`/`NULL`-free-is-a-no-op), and
`FreeTagItems` on a never-allocated address fails loudly, matching
`crate::execmem`'s `FreeVec`/`crate::execchunk`'s established
diagnostic style. Full `cargo test --all` (508 passed), `cargo clippy
--all-targets`, `cargo fmt --all` clean.

## `mathffp.library` (vamos gap audit, Tier 1 continued) -- 2026-08-19

Second cheap item from the vamos coverage audit: a whole new library
base, but the FFP encoding machinery (`ffp_to_f32`/`f32_to_ffp`) already
existed in `crates/volamos-core/src/mathlibs.rs` from `mathtrans.library`'s
transcendental functions, so this was mostly a thin arithmetic wrapper
layer. LVO table generated with the existing `tools/gen_lvos.py`
against AROS's `workbench/libs/mathffp/mathffp.conf` (commit
`bfc27c04c63b89288a1ef066cbdd370dc4fc7130`), `--start-bias 24` (the
`.conf` omits the standard 4-slot `OpenLib`/`CloseLib`/`Expunge`/
`Reserved` preamble other `.conf`s spell out explicitly) -- cross-checked
against the NDK's own `mathffp_lib.fd` (`##bias 30`) before trusting it,
same result. New `MATHFFP_LIBRARY_BASE` (`0x1BB0`), `TRAP_TABLE_SIZE`
grown by one more `0x200` chunk (`0x1A00` -> `0x1C00`) for it, same
established pattern as every previous math-library addition. Added to
`STANDARD_WORKBENCH_LIBRARIES` (always-present, like its siblings).

**Real, well-known historical AmigaOS quirk, confirmed rather than
assumed**: `SPSub`/`SPDiv`'s arguments are effectively reversed from
what their names suggest. Traced against AROS's own `spsub.c`/`spdiv.c`
(the NDK Autodoc/`.fd`/`.conf` only give parameter *names*
`leftParm`/`rightParm`, not which one wins): `SPSub(leftParm=D1,
rightParm=D0)` literally computes `rightParm - leftParm`, and
`SPDiv` computes `rightParm / leftParm` -- confirmed empirically here
too (`sp_sub_computes_right_minus_left_not_left_minus_right`/
`sp_div_computes_right_divided_by_left_not_left_divided_by_right`
end-to-end tests, which would have caught the naive "obviously
correct" order immediately -- and initially did, in a first draft of
the handler before the AROS source was checked). `SPAdd`/`SPMul`/
`SPCmp` are natural, commutative/left-vs-right order as expected --
only the subtract/divide pair has this bug-for-compatibility behavior.
Reproduced faithfully rather than "fixed," since real guest code
compiled against real `mathffp.library` already accounts for it.

Full `cargo test --all` (518 passed), `cargo clippy --all-targets`,
`cargo fmt --all` clean. This closes out Tier 1 of the vamos coverage
audit; Tier 2 (semaphore list functions, `RunCommand`) next.

## `exec.library`'s public `SemaphoreList` family (vamos gap audit, Tier 2) -- 2026-08-19

`FindSemaphore`/`AddSemaphore`/`RemSemaphore`/`ObtainSemaphoreList`/
`ReleaseSemaphoreList` -- the rest of the `SignalSemaphore` API not
already covered by `crates/volamos-core/src/execsem.rs`'s existing
`InitSemaphore`/`ObtainSemaphore`/`ReleaseSemaphore`/`AttemptSemaphore`.
These all revolve around `ExecBase.SemaphoreList`, a real public,
named-semaphore list this runtime didn't have yet -- but `ExecBase.LibList`
(`EXEC_BASE_LIBLIST_OFFSET`) already established exactly this pattern
(a real walkable `struct List` on the fake `ExecBase`, initialized by
`Runtime::new`), so this was "do that again," not a new design.

New `EXEC_BASE_SEMAPHORELIST_OFFSET` (532), derived field-by-field the
same way as `EXEC_BASE_LIBLIST_OFFSET`/`EXEC_BASE_ATTNFLAGS_OFFSET`
(continuing past `LibList` through `PortList`/`TaskReady`/`TaskWait`/
`SoftInts[5]`/`LastAlert[4]`/`VBlankFrequency`/`PowerSupplyFrequency`),
cross-checked by landing exactly on the two already-verified offsets
(296, 378) along the way. `Runtime::new`'s zero-then-populate span
extended to cover it, initialized as a real empty list via
`crate::execlist::init_list_header` (the same helper `ExecBase.LibList`
uses).

Algorithms traced against AROS's `rom/exec/addsemaphore.c`/
`remsemaphore.c`/`findsemaphore.c`/`obtainsemaphorelist.c`/
`releasesemaphorelist.c` (NDK documents the API shape, not the
algorithm): `AddSemaphore` calls `InitSemaphore` then `Enqueue`s
(priority-ordered, not a plain `AddTail`) onto `SemaphoreList`;
`RemSemaphore` is a plain `Remove`; `FindSemaphore` is `FindName` over
the list; `ObtainSemaphoreList`/`ReleaseSemaphoreList` iterate an
arbitrary caller-supplied list (not necessarily `SemaphoreList`
itself -- real callers often build their own), applying the same
per-semaphore obtain/release algorithm as the singular calls. Reused
`crate::execlist`'s existing `enqueue_impl`/`remove_impl`/
`find_name_impl` (all promoted from private to `pub(crate)` for this)
rather than reimplementing list traversal a third time.

`execsem.rs`'s existing `obtain_semaphore_handler`/
`release_semaphore_handler` were refactored to share their core
algorithm (`obtain_semaphore_impl`/`release_semaphore_impl`, returning
`Result<(), u32>` -- the conflicting owner -- rather than a
`DispatchError` directly) with the new List variants, so each call
site wraps the same logic in its own LVO/handler-name-correct
diagnostic. Same "single-tasking means contention is always a bug"
philosophy as the original four calls: `ObtainSemaphoreList` fails the
whole call loudly at the first semaphore it can't obtain, rather than
attempting the real algorithm's partial-wait-then-retry dance (which
needs another task to eventually release it -- impossible here).

Full `cargo test --all` (522 passed), `cargo clippy --all-targets`,
`cargo fmt --all` clean. This closes out Tier 2's semaphore half; only
`RunCommand` (needs the nested-run callback wiring `System()`/
`Execute()` already use) remains before Tier 3 (`locale.library`/
`intuition.library`, pending Simon's always-present-vs-disk-gated
design call).

## `dos.library`'s `RunCommand` (vamos gap audit, Tier 2 complete) -- 2026-08-19

Simon confirmed the design question above (`locale.library`/
`intuition.library` should join `STANDARD_WORKBENCH_LIBRARIES` --
always present, matching real ROM-resident hardware behavior; deferred
to Tier 3, next).

`RunCommand(seg, stack, paramptr, paramlen)` turned out architecturally
bigger than "reuse `System()`/`Execute()`'s nested-run wiring
directly," the way the plan first estimated -- worth recording why, not
just what shipped. Real `RunCommand` takes an *already-`LoadSeg`'d*
seglist and runs it in place; this runtime's `build_seglist` bakes
absolute addresses into that seglist's code via one-time `RELOC32`
fixups (see `crate::dosseg`'s module docs), so the loaded bytes are
only valid at the exact guest addresses they were relocated for --
copying them into a fresh nested `Runtime`'s own memory (a different
base address) the way `System()`/`Execute()`'s `run_nested_program`
does for a *host path* would silently corrupt every such pointer.
Running the segment in place, in the parent's own memory, was also
ruled out: `execfmt.rs`'s `Supervisor` handler is this runtime's only
precedent for "step the CPU mid-handler," and it explicitly does *not*
support the stepped routine making further library calls (a real,
documented limitation, not an oversight) -- exactly what running a
whole independent AmigaOS program needs.

Resolved by leaning on the *very* common real-world pattern instead:
`LoadSeg` immediately followed by `RunCommand` on that same, unmodified
seglist (never "patch the loaded code, then run it," a genuine but rare
technique this approach doesn't support -- documented as a deliberate
trade-off, not silently). `crate::dosfile::DosState` gained
`seglist_host_paths: HashMap<u32, PathBuf>`, populated by `LoadSeg`
alongside the existing `seglists` map, remembering *where the bytes
originally came from* rather than reusing the already-loaded copy.
`RunCommand` looks that host path back up and re-runs it through the
exact same `System()`/`Execute()` nested-run callback (`SystemRunner`),
sidestepping the relocation problem entirely (a fresh load into a
fresh memory space gets fresh relocations, exactly like `System()`
already does) at the cost of that one documented edge case.

`SystemRequest` gained a `stack_size_override: Option<u32>` field so
`RunCommand`'s own explicit `stack` argument (which `System()`/
`Execute()` don't have) actually reaches the nested run instead of
silently falling back to the parent's `--stack`/default --
`crates/volamos/src/main.rs`'s installed runner now does
`req.stack_size_override.unwrap_or(nested_stack_size)`.

New fixture `fixtures/runcmdtest` (`.s` + `gen_runcmdtest.py`, same dual
convention as `systest`), reusing the existing `echoargs` fixture as
the nested target: `LoadSeg("TEST:echoargs")` -> `RunCommand(seg, 8192,
"run cmd", 7)` -> `UnLoadSeg` -> distinctive exit 43. New end-to-end
test `crates/volamos/tests/runcmdtest_e2e.rs` (mirroring
`dosseg_e2e.rs`) proves the nested run's output interleaves correctly
and control returns to the parent afterward, both with and without a
`Vfs` installed.

Full `cargo test --all` (526 passed, including the 2 new end-to-end
tests), `cargo clippy --all-targets`, `cargo fmt --all` clean. This
closes out Tier 2 of the vamos coverage audit entirely; only Tier 3
(`locale.library`, `intuition.library`) remains.

## `locale.library` (vamos gap audit, Tier 3 first half) -- 2026-08-19

Simon confirmed the design question flagged in Tier 2's entry:
`locale.library` (and `intuition.library`, next) join
`STANDARD_WORKBENCH_LIBRARIES` -- always present, matching real
ROM-resident KS/WB 3.1 behavior, not disk-gated.

Scope matches vamos's own (per the original audit): character
classification, case conversion, locale-aware string compare, and a
minimal `OpenLocale`/`CloseLocale` -- explicitly *not* a real
multi-locale/catalog system (no `LC:`-directory scanning, no
translated catalogs). Every function ignores its `locale` argument:
this runtime only ever has one behavior to offer (the classic Amiga
"international mode" charset), so a real vs. fake `Locale*` can't
change anything.

**Charset verification, prompted by Simon's own note to double-check
"Latin-7" before assuming it**: the NDK's `libraries/locale.h`
documents `loc_CodeSet` as "always 0 for now" -- no numbered codeset
registry existed yet in the V40-era library this runtime targets, and
codeset 0 conventionally means the classic built-in Amiga charset,
which is Latin-1 (ISO-8859-1), not Latin-7 (the Baltic variant) --
confirmed with Simon directly rather than silently picking either.
Reuses `crate::utility`'s existing `amiga_tolower`/`amiga_toupper`
(now `pub(crate)`) directly rather than re-deriving the same
case-mapping data a second time, keeping the two modules' charset
behavior identically consistent by construction.

**LVO table provenance note, a genuine exception worth recording**:
AROS's own `locale.conf` has drifted from real V40's function
ordering -- it defines a real `LocalePrefsUpdate` function occupying
the exact slot real Kickstart 3.1's ROM only ever reserved as an
anonymous, uncallable private vector (confirmed by cross-checking
against the local NDK's `locale_lib.fd`, the same "cross-check, don't
source from" pattern the `mathffp.library` session entry used). The
generated table still needed only a mechanical parameter change to
stay correct: `--start-bias 30` instead of the usual `24` (one extra
reserved slot specific to `locale.library`'s real ROM history, beyond
the standard 4-slot `OpenLib`/`CloseLib`/`Expunge`/`Reserved`
preamble) -- every real, implemented LVO offset (`CloseCatalog`
through `StrnCmp`) lands exactly on real V40's numbers with that one
flag, sanity-checked in the generated file's own test.

Verified: 8 new unit/end-to-end tests (including a real regression
catch mid-session -- an early test draft called `ConvToUpper` at the
wrong LVO, caught immediately by the test itself rather than shipped
silently). Full `cargo test --all` (530 passed), `cargo clippy
--all-targets`, `cargo fmt --all` clean.

## `intuition.library` stub (vamos gap audit, Tier 3 complete) -- 2026-08-19

Second and last item of Tier 3: a thin stub matching vamos's own scope
exactly -- `DisplayAlert`, `AutoRequest`, `EasyRequestArgs`,
`CurrentTime`, nothing else. This runtime has no display/windowing
model at all, so `AutoRequest`/`EasyRequestArgs` (which report *which
button a real user pressed*) return a fixed default (`TRUE`/`0`
respectively) rather than trying to guess -- an inherent, documented
limitation of a headless stub. `DisplayAlert` mirrors
`exec.library`'s own `Alert` handler exactly (same `AT_DeadEnd`
semantics, same unconditional stderr logging, same fail-loud-on-
dead-end behavior) since it's Intuition's own presentation layer for
the identical underlying alert. `CurrentTime` is the one genuinely
real function here -- honest host wall-clock time, reusing
`crate::exectask::host_time_secs_micro` (now `pub(crate)`), the same
source `timer.device`'s `GetSysTime` already uses.

**LVO table provenance, another real gotcha caught by verification,
not assumed**: unlike `locale.library`'s single mid-table insertion,
intuition.library's LVO table needed two independent fixes. First,
AROS's `intuition.conf` contains an unsupported `.inlineguard`
directive `tools/gen_lvos.py` can't parse, positioned safely past
every function this runtime implements -- worked around by feeding
the tool a locally truncated copy of the source ending right after
`SysReqHandler` (one entry past `EasyRequestArgs`), documented here
rather than silently. Second, and more importantly: a first
generation attempt (default `--start-bias`, i.e. `0`) produced offsets
exactly `24` off from the real, NDK-cross-checked values for all four
target functions (`CurrentTime`/`DisplayAlert`/`AutoRequest`/
`EasyRequestArgs`) -- caught immediately by checking the `--sanity`
flags' *effect*, not just their presence, after learning (by reading
`tools/gen_lvos.py`'s own source) that `--sanity` only embeds a Rust
test assertion at generation time, it does **not** validate anything
until that test actually runs. Fixed with `--start-bias 24` (the
standard 4-slot library preamble locale.library's own `.fd`
uniquely lacked, but intuition.library's does have, unlike locale's
extra reserved slot).

**Base address, one more real deviation from the established chunked
layout**: `intuition.library`'s deepest implemented LVO
(`EasyRequestArgs` at `-588`) doesn't fit the usual 512-byte
per-library trap-table chunk's `432`-byte negative-offset headroom --
`INTUITION_LIBRARY_BASE` gets a double-size, 1024-byte chunk instead,
`TRAP_TABLE_SIZE` grown by `0x400` (not the usual `0x200`) to match.

`intuition.library` joins `STANDARD_WORKBENCH_LIBRARIES` (always
present), same confirmed design decision as `locale.library`. Also
fixed 3 pre-existing `backend.rs` unit tests whose hardcoded `0x2000`-
byte test memory no longer had room for the grown `TRAP_TABLE_END`
(bumped to `0x3000`) -- caught immediately by the full test-suite run
this session's own standing verification discipline requires before
any commit, not shipped broken.

Verified: 6 new tests (including both `DisplayAlert` branches).
Full `cargo test --all` (536 passed), `cargo clippy --all-targets`,
`cargo fmt --all` clean. **This closes out the entire vamos coverage
gap audit** -- every tier (cheap `AllocateTagItems`/`FreeTagItems`/
`mathffp.library`, moderate semaphore-list-family/`RunCommand`, bigger
`locale.library`/`intuition.library`) from the original plan is now
implemented, tested, and documented.

## `intuition.library` default screen + `OpenWindow`/`CloseWindow` (2026-08-27)

Extended the thin stub above with a minimal-but-real `Screen`/`Window`
model, at Simon's request: "we don't even really need window support
for most things, just the actual screen, then stub out openwindow etc,
but allow apps to get details and get a virtual lock on a screen." A
single always-available default public screen (`"Workbench"`,
640x200x1, `WBENCHSCREEN`), lazily allocated on first use
(`intuition::ensure_default_screen`, mirroring `OpenLibrary`'s
lazily-created fake libraries), backs `GetScreenData` (now honestly
copies real `Width`/`Height`/`Flags`/etc. instead of always returning
`FALSE`), `LockPubScreen` (returns the real screen for `NULL` or
`"Workbench"`, honestly `NULL` for any other name -- no other screen
exists), and `UnlockPubScreen` (no-op, no lock-count tracking).

`OpenWindow`/`CloseWindow` go one step further: `OpenWindow` returns a
real `struct Window` with correctly wired `WScreen` (the default
screen, or the caller's own if given), `RPort` (a fresh `RastPort`
pointed at the screen's `BitMap`), and `UserPort`/`WindowPort` (a real
no-op `struct MsgPort`, reusing `crate::execlist::init_msg_port_fields`
-- it will simply never receive an `IntuiMessage`, there being no user
input to report). Nothing is ever rendered or drawn; a program that
only *holds onto* its window handle (passes it around, queries its
geometry, polls its empty `UserPort`) works, one that expects to
actually see pixels or receive real IDCMP events does not -- the same
class of limitation `AutoRequest`/`EasyRequestArgs` already have.
`OpenScreen`/`CloseScreen` stay deliberately unregistered: almost
every guest program that touches Intuition just wants the one screen
that's always there, not to create its own.

All new struct byte offsets (`SCR_*`/`WIN_*`/`VP_*`/`RP_*`/`BM_*`/
`NW_*`) are hand-computed from the NDK 3.2 headers
(`intuition/screens.h`, `intuition/intuition.h`, `graphics/view.h`,
`graphics/rastport.h`, `graphics/gfx.h`) using m68k's word (not long)
struct alignment, same provenance discipline as `doslock.rs`'s
`FL_*`/`FIB_*` consts. Two deliberate, documented approximations:
`Screen`'s embedded `Layer_Info` is a generously-sized opaque zeroed
blob (nothing reads its fields -- there's no `layers.library` here),
and `Window`'s private tail past `MoreFlags` isn't reproduced at all
(per the header's own "Intuition Private, DO NOT USE" comment).
`IntuitionState` (the default screen's guest address) threads through
`HandlerContext` exactly like `BsdSocketState` already does.

Verified: 6 new/rewritten end-to-end tests (`GetScreenData` real
copy, `LockPubScreen` default-screen hit and unknown-name miss,
`OpenWindow`/`CloseWindow` round-trip, `OpenWindow`'s
`WScreen`/`RPort`/`UserPort` wiring). Full `cargo test --all` (666
passed), `cargo clippy --all-targets`, `cargo build --workspace`
clean.

## `graphics.library` `OpenFont`/`CloseFont`, topaz 8 only (2026-08-27)

Extended the screen/window work above with a fake-but-honest `OpenFont`,
at Simon's request, scoped tightly to "only for topaz 8" -- the one
font this runtime can make a genuinely correct claim about. Topaz 8
(the built-in 8x8 fixed-pitch ROM font) has fixed, well-documented
historical metrics, unlike a screen's pixel geometry (plausible but
unverifiable without real hardware); `OpenFont({ta_Name: "topaz.font",
ta_YSize: 8, ...})` now returns a real `struct TextFont` with genuinely
correct `tf_XSize`/`tf_Baseline`/`tf_BoldSmear`/`tf_LoChar`/`tf_HiChar`
(`8`/`6`/`1`/`0`/`255`) -- `tf_CharData` stays `NULL` (no glyph bitmap
data, matching the default screen's `BitMap.Planes[]`). Any other name
or `ta_YSize` fails with `NULL`, the same outcome a real machine gives
for a disk font that isn't installed. `CloseFont` frees the `TextFont`
and its name string. No `TextLength`/`TextExtent`/`SetFont` or any
other function -- deliberately out of scope for this pass.

`graphics.library` previously had **zero** LVOs registered at all (a
generic `STANDARD_WORKBENCH_LIBRARIES` fake-succeed-then-unhandled
library) -- promoting it to a real library (own base, own dispatch
table, `registry.register_real`) needed a first-ever
`crates/volamos-core/src/lvos/graphics.rs`, generated with
`tools/gen_lvos.py` against AROS's `rom/graphics/graphics.conf`
(commit `05c3f84db3844f8b68b9d2c3ea264a42700c4ae0`, `--start-bias 24`,
same "standard 4-slot preamble" reasoning as `intuition.library`).
Cross-checked `OpenFont`/`CloseFont`'s generated offsets (`-72`/`-78`)
against the NDK's own `lvo/graphics_lib.i` before trusting them -- both
matched exactly. `GRAPHICS_LIBRARY_BASE` (`0x2400`) is a new standard
512-byte chunk right after `BSDSOCKET_LIBRARY_BASE`'s, `TRAP_TABLE_SIZE`
grown from `0x2400` to `0x2600` to fit it (same "grow by one chunk"
pattern every real-library addition here has followed).

`struct TextAttr`/`struct TextFont` byte offsets are hand-computed from
`<graphics/text.h>` (plus `<exec/ports.h>`'s `struct Message` for the
embedded `tf_Message`) using m68k word alignment, same discipline as
`crate::intuition`'s `SCR_*`/`WIN_*` consts -- no existing struct
layout to build on, this is graphics.library's first.

Verified: 4 new end-to-end tests (topaz-8 real metrics, wrong-name
failure, wrong-size failure, open/close round-trip) plus the generated
table's own LVO sanity test. Full `cargo test --all` (671 passed),
`cargo clippy --all-targets`, `cargo fmt --all` clean.

**Same-day fix -- `GRAPHICS_LIBRARY_BASE` chunk-overlap bug (the
`docs/known-issues.md` `OpenWindow` illegal-opcode crash)**: the first
version of this work placed `GRAPHICS_LIBRARY_BASE` at `0x2400` -- the
chunk *start*, not the established chunk-plus-`0x1B0` base position --
so `OpenFont`(-72)/`CloseFont`(-78)'s trap words landed at
`0x23B8`/`0x23B2`, inside `bsdsocket.library`'s positive-offset `struct
Library` header. Under `--net`, `enable_bsdsocket`'s
`write_library_node(0x23B0)` zeroed its header and erased both trap
words (plus the region's `UNKNOWN_SLOT` prefill), so a guest's
`OpenFont` call executed the zeroed header bytes as instructions
(`0x0000` = a legal `ORI.B`, silently sliding 4 bytes at a time) until
the first illegally-decoding word: `lib_Revision` = 10 = `0x000A` at
`0x23C6` -- exactly the known-issues note's mystery `Illegal { opcode:
10 } at 0x000023c6`. The note's stack-corruption theory was wrong, and
its "ruled out: unregistered LVO" reasoning missed that the trapped PC
*slides away* from the call site rather than stopping at `base - N`.
Fixed by moving the base to `0x25B0`; re-running the note's exact
`AExplorer --net` repro now shows the previously-invisible
`graphics.library(-72) -> OpenFont` dispatching cleanly right after
`OpenWindow`, with the run ending at an honest, *named* unhandled-call
diagnostic instead: `graphics.library/SetFont (-66)`, the real next
gap. Debugging lesson: a trap landing at a *positive* offset from some
library's base is a sign the CPU executed its way into a `struct
Library` header, and the first suspect should be whatever zeroed that
header's prefilled trap words.

**Follow-up, same day -- `SetFont`**: the diagnostic above named the
next gap precisely, and it's the cheapest kind: `SetFont` is a pure
RastPort field update (`rp_Font` + `TxHeight`/`TxWidth`/`TxBaseline`
from the font's own metrics, `TxSpacing`/`AlgoStyle`/`TxFlags`
cleared, per the Autodoc's "clears the effect of any previous soft
styles"), nothing rendered, so nothing faked. `NULL` font is a quiet
no-op (the Autodoc documents `SetFont(rp, 0)` as discouraged and
broken on real releases). New `RP_FONT`/`RP_TX*` offset consts from
`<graphics/rastport.h>`, same derivation discipline. AExplorer now
gets through `OpenFont` -> `SetFont` and stops at `SetAPen` (-342) --
the start of its actual render sequence (pen state, then presumably
`Move`/`Text`/`RectFill`), a scope decision deliberately left for
later rather than chased one call at a time. 2 new tests (metrics
copy, `NULL` no-op); full suite 673 passed, clippy/fmt clean.

**Render-call batch, same day (Simon: "fine pretending to succeed
with those")**: `SetAPen`/`SetBPen`/`SetDrMd`/`Move` store honestly
into the RastPort (`FgPen`/`BgPen`/`DrawMode`/`cp_x`/`cp_y` -- pure
field updates, the real functions' entire visible effect minus
pixels); `Draw` draws nothing but still moves the pen to its endpoint
(its documented state side effect); `Text` renders nothing but
advances `cp_x` by the text's width, and `TextLength` returns that
width -- both *genuinely correct*, not pretend, for fixed-width topaz
8 (`count * (TxWidth + TxSpacing)`); `RectFill`/`SetRast` pretend to
succeed with no side effects; `WaitTOF`/`WaitBlit` return immediately
(no beam, no blitter -- "done" is the honest answer). With these,
AExplorer runs its **entire lifecycle**: draws its full window UI
(Move/Text pairs), closes it, then `socket`/`setsockopt`/`bind`/
`listen`/`WaitSelect` -- the graphics gap-chain is closed and the
remaining AExplorer blocker moved to bsdsocket behavior (`WaitSelect`
returns something it treats as fatal -> error window -> clean
teardown), a separate investigation. 2 new tests (setter round-trip
incl. `Draw`'s pen move; `Text`/`TextLength` width math); full suite
675 passed, clippy/fmt clean.

## DiskSpeed 4.2 end-to-end: chip-mem hunk flags, AddBuffers, AddTask/RemTask (2026-08-29)

New corpus binary at Simon's request: MKSoft `DiskSpeed` 4.2 (1992,
`~/src/emulator_disk_speed/bootvol/C/DiskSpeed`). Three real gaps
closed, each surfaced in sequence by the previous fix:

**Loader: memory-flag bits on body hunk-type words.** The header size
table already masked `MEMF_CHIP`/`MEMF_FAST` bits (30/31), but the
`HUNK_CODE`/`HUNK_DATA`/`HUNK_BSS` type longwords *in the file body*
carry the same encoding (both bits set = an extra memory-attributes
longword follows) and weren't masked -- DiskSpeed's data hunk is
`0x400003EA` (`HUNK_DATA` + chip, for its trackdisk I/O buffers) and
failed to load at all. Masked in both `parse_node` read sites (body
type + the block-scan loop's put-back path).

**`layers.library` joins `STANDARD_WORKBENCH_LIBRARIES`** -- it's
ROM-resident on every real Kickstart, and DiskSpeed opens it for its
GUI; the open must succeed even with no LVOs registered.

**`dos.library/AddBuffers`** (in `dosdevlist.rs`): pretend-succeed
with a tracked global count (`DosState::fs_buffers`, starts 30, delta
applied, min 1) -- `D0` = `DOSTRUE`, `IoErr()` = count, the documented
V36+ contract. **`exec.library/AddTask`/`RemTask`** (in
`exectask.rs`): `AddTask` returns the task pointer but never schedules
it (single-tasking runtime); DiskSpeed's CPU-availability counter task
therefore never counts, and DiskSpeed's own calibration *detects*
that and cleanly disables its CPU metric ("No CPU Speed Rating") --
graceful degradation, not a crash. `RemTask` is a no-op for
never-scheduled tasks, fails loudly for `NULL`/self.

Result: `DiskSpeed FAST LONG` runs the complete benchmark suite
end-to-end (all four buffer sizes, create/write/read results,
honestly measuring the host-backed VFS). Two non-obvious repro
gotchas, recorded for future sessions: DiskSpeed with **no arguments
selects no tests** (its pre-ReadArgs parser needs `ALL` or specific
switches -- an argless run doing calibration then exiting 0 is
*correct*), and its test directory is named `" DiskSpeed Test
Directory "` with a **leading and trailing space** (a leftover from a
crashed run makes the next run fail with "Could not create test
directory"; `rm` the exact name). Known cosmetic gap: `Device:` /
`Buffers:` line shows `<information unavailable>` (DiskSpeed can't
name the current dir's device -- same "Mounted disks" cosmetic
family as the Info command's gap).

## Out of scope for all phases (separate future proposals, unchanged)

GUI tier via AROS library ports; ARexx port bridging; native macOS
.app bundle generation. Also fixed non-goals: real rendering/display
(no pixels ever drawn, no custom-chip access), real IDCMP input (no
user to generate it), no cross-process IPC/message-port bridging —
console tools only. (Amended 2026-08-19: `crate::intuition` is a real
but deliberately thin exception — four headless-safe stub calls,
matching vamos's own same-scoped coverage, not a real GUI
implementation; see that module's own docs. Amended again 2026-08-27:
`crate::intuition` now also models one always-open default `Screen`
and `OpenWindow`/`CloseWindow`-created `Window`s honestly, still with
no display behind them — see that module's own docs and this file's
2026-08-27 dated entry above.)

## CLARIFYING QUESTIONS (open as of start of Phase 2)

1. **fd/SFD decision — one-time sign-off.** The decision above (AROS
   SFDs as reference, codegen extracting *only* name/LVO/register
   facts into checked-in MIT/Apache Rust tables, SFDs never vendored)
   is made and Phase 2 proceeds on it. It rests on the position that
   ABI facts are not copyrightable expression. If you're not
   comfortable with that position for a project you distribute under
   MIT OR Apache-2.0, say so now — the fallback (hand-typed tables
   from documentation, call-by-call) changes T7's mechanics but
   nothing downstream. Note the proposal's premise that vamos's
   tables are "BSD-ish" was wrong: amitools is GPLv2, so that option
   was never actually clean.
2. **Phase 4 external tools — decided 2026-08-18.** The three-oracle
   harness depends on AmiBake and Copperline, neither of which this
   repo controls (plus vamos, which is pip-installable).
   **Copperline** is a real, actively developed Rust Amiga emulator
   (cycle-accurate OCS/ECS/AGA, 68000-68040) with a JSON-RPC control
   protocol (`copperline-ctl`) aimed at scripts/agents — confirmed as
   the real-Kickstart oracle for Phase 4, as originally proposed (not
   swapped for the also-available `amiberry` MCP server; the two could
   be added as a cross-check later, but that's not required to start).
   **AmiBake** is Simon's own tool, in early private development at
   `~/src/amibake` (not yet public/released) — a manifest-driven Amiga
   test-image builder ("a Dockerfile for Amiga setups": pick a base
   OS, list packages/versions, a machine variant, emit a bootable
   image plus matching emulator config). It already targets emitting
   both `copperline` and `amiberry` configs from one manifest. Status
   as of 2026-08-18: `lint` and the resolver work; AROS-base
   build/boot is done; OS 3.x bases (needed for this project's KS/WB
   3.1 target) land around its milestone M8, still ahead. Consequence
   for this repo: Phase 4 cannot start in earnest until AmiBake's
   OS3.x-base milestone lands, since Phase 4's fixture parity depends
   on AmiBake producing real Workbench 3.1 images, not just AROS ones.
   Kickstart image sourcing for `REAL_ROM_B64` remains open — Simon
   holds that decision personally (Cloanto/Hyperion-copyrighted binary,
   never committed to this repo) and it isn't blocking today.

   **Update, 2026-08-19: AmiBake has reached M8** — the OS 3.x-base
   blocker named above is cleared. The real-Kickstart column of Phase
   4's three-oracle harness is no longer blocked on external tooling;
   the `REAL_ROM_B64` image-sourcing question above is still open and
   still Simon's call, but that's the only remaining blocker. Phase 4
   itself hasn't been picked up yet (this session only built the
   `vamos`-only two-oracle subset, see its own dated entry) — noting
   the status change here for whenever it is.
3. **Empirical corpus — decided 2026-08-18, disk source refined
   2026-08-18.** Primary real-world test corpus: the **AmigaDOS `C:`
   Shell commands** from a genuine Workbench disk (`List`, `Copy`,
   `Assign`, `Type`, `Dir`, `Echo`, etc.) — pure `dos.library`/
   `exec.library`/`utility.library` consumers with no GUI/custom-chip
   surface at all, ~70 small, independently-testable binaries giving
   broad `dos.library` coverage. Source disk: **Workbench 3.1.4**
   (dos.library V46), not the original 3.1 (V40) media — Simon's
   reasoning: 3.1.4 is Hyperion's own consolidated bug-fix-only re-issue
   of 3.1, so its `C:` binaries are a definitively consistent,
   single-source artifact, unlike original 3.1 media which shipped in
   several slightly different regional/patch revisions over the years.
   This is a source-of-binaries choice, not a change to the project's
   compatibility *target* — [[project-kickstart-target|KS/WB 3.1 (V40)
   stays the first-stage target]], and Phase 4's real-Kickstart oracle
   baseline is still pinned at 3.1; 3.1.4 is "3.1 plus fixes," so its
   `C:` commands are expected to behave identically for anything this
   runtime implements against the V40 API surface. Coverage
   (including `ReadArgs`, implemented 2026-08-18 — see Phase 3's entry
   — since every `C:` command uses the standard `ReadArgs` template
   convention), already the kind of corpus vamos itself is validated
   against
   ("general file utilities" in the original proposal). Preferred over
   a68k/vbcc as the *first* corpus: smaller, more numerous, and lower
   risk of hitting an unimplemented call deep into a multi-pass build.
   **Licensing note, same treatment as Phase 4's `REAL_ROM_B64`
   pattern**: real `C:` command binaries are Commodore/Hyperion
   copyrighted files that only exist on an actual Workbench disk —
   they must never be committed to this repo as fixtures. Testing
   against them is a **local, opt-in, user-supplied** activity (point
   the runtime at your own legitimate Workbench 3.1.4 disk image), not
   something CI can run unconditionally. **Follow-on, once the real
   `C:` commands work**: test AROS's own command-line equivalents next
   — same command set, functionally, but AROS's binaries are buildable
   from openly licensed source (APL 1.1), so unlike the real Workbench
   disk they could plausibly be built and even committed as CI fixtures
   later, without the opt-in/never-vendored constraint. Useful as a
   second, more-available corpus and as an interesting three-way check
   in its own right (real KS 3.1 binary vs. AROS binary vs. volamos),
   though that's a nice-to-have, not required. a68k/vbcc/SAS/C remain
   good *later* corpus candidates once `C:` commands pass, especially
   for exercising `System()`/`Execute` and multi-pass toolchain flows.

(Resolved, for the record: the `m68k` crate pin `=0.10.14` is still
the newest release as of 2026-08-18 — no churn action needed; and
ReadArgs placement is decided — stretch goal in T12, otherwise Phase
3.)

## Configurable guest RAM size (`--ram`) — 2026-08-19

While verifying the userdocs `--stack` examples (see the userdocs
work above), found a real bug: total guest address space was a fixed
`GUEST_MEMORY_SIZE = 1 MiB` constant in `crates/volamos/src/main.rs`,
and a `--stack` value close to or exceeding it left
[`Runtime::new`]'s own guest heap setup no room at all, panicking deep
inside `exectask.rs`'s `create_current_task` (`.expect("guest heap has
room for the fake current task struct")`) instead of failing cleanly.
Simon: *"I'd rather make the max ram configurable, 1mb feels quite
low"* — fix it now, not just file an issue.

Changes, all in `crates/volamos/src/main.rs`:

- New `--ram SIZE` flag (same `K`/`M`-suffixed byte-count syntax as
  `--stack`), replacing the fixed `GUEST_MEMORY_SIZE` constant with
  `DEFAULT_RAM_SIZE = 16 MiB` (comfortable headroom over the old 1 MiB
  ceiling, still trivial for any modern host to allocate) and an
  `Options.ram_size: u32` field threaded through `run()` and
  `run_nested_program()` (so a nested `System()`/`Execute()`/
  `RunCommand` run gets the same `--ram` as its parent, mirroring how
  `--stack`/`--cpu`/`--fpu` already propagate).
- Generalized `parse_stack_size` into `parse_byte_size(flag, s)` so
  both flags share one parser/error-message path.
- New `MIN_HEAP_HEADROOM = 4096` constant and `check_ram_fits(load_end,
  stack_size, ram_size)` helper: called upfront in both `run()` and
  `run_nested_program()` right after the program is loaded (so
  `load_end` is known), before `Runtime::new` ever runs. `run()`
  returns a clean `Err` describing exactly what's too big; nested runs
  return `-1`, consistent with `run_nested_program`'s existing "couldn't
  run it" convention (no message — the same as its other early-return
  failure paths).
- Manually verified both directions: `--stack 4194304 fixtures/hello`
  (previously a panic) now runs cleanly under the new 16 MiB default;
  `--ram 8K --stack 8K fixtures/hello` now produces a clear
  `--stack ... is too large for --ram ...` error instead of a panic.
- Updated `userdocs/CLI-Reference.md` (new `--ram` section, replaced
  the "Known limitation" panic warning under `--stack` with the new
  clean-error example) and `userdocs/Changelog.md` (removed the
  now-fixed limitation bullet, noted `--ram` under Unreleased). Full
  `mkdocs build --strict` re-verified clean.
- `cargo build --all`/`test --all`/`clippy --all-targets`/`fmt --all --
  check` all clean (new unit tests for `parse_byte_size` under both
  flag names and for `check_ram_fits`'s accept/reject/overflow cases).

## Config file support (`~/.volamos` + local `.volamos` override) — 2026-08-19

Implements GitHub issue #5. Simon's design: `~/.volamos` holds global
defaults for the CLI's own scaffolding flags; a `.volamos` in the
current directory overrides it for per-project settings; explicit CLI
flags win over both. Clarified this session: plain `KEY=value` file
format (no new dependency), local filename `.volamos` (same name as
the global one), and — the one genuinely subtle design point — for
repeatable settings (`-V`/`-a`) entries from every source all apply,
but where the *same* `NAME:` appears in more than one source, the
higher-precedence source's mapping wins for that name specifically
(not "local file present at all means ignore global's entries").

New `crates/volamos/src/config.rs`:

- `Overrides` — every singular field `Option<T>` (`None` = "not set by
  this source"), `volumes`/`assigns` plain `Vec`s. The shared currency
  for "a partial settings layer," used for both a parsed config file
  and (see below) the CLI's own raw arguments.
- `parse(source: &str) -> Result<Overrides, String>` — pure, no I/O;
  `KEY=VALUE` per line, `#` comments, blank lines ignored, errors name
  the exact line number. Reuses `crate::parse_byte_size`/
  `parse_cpu_type`/`split_name_value` (already private top-level items
  in `main.rs`, visible to a submodule without needing `pub`) rather
  than duplicating that parsing logic.
- `merge(higher, lower) -> Overrides` — the key insight making the
  merge-semantics decision fall out of *existing* code rather than
  needing new logic: `volamos-core`'s `vfs.rs` `lookup_volume`/
  `lookup_assign` already resolve a name via `.find()`, i.e.
  first-match-in-the-Vec wins. So `merge` just concatenates
  `higher.volumes ++ lower.volumes` (same for `assigns`) — a `NAME:`
  present in both resolves to `higher`'s mapping automatically, a name
  present in only one source comes through unaffected, with zero
  changes needed in `volamos-core` itself.
- `load_all()` — reads `~/.volamos` (from `$HOME`) and `./.volamos`
  (from the process's own cwd), each optional (`Ok(None)` if missing,
  not an error), merges local-over-global.

`main.rs` changes: `parse_args` (the existing CLI parser, hardcoding
built-in defaults inline) couldn't tell "explicitly set on the CLI"
from "left at its default" -- exactly the distinction needed to know
whether a config-file value should apply. Split into
`parse_args_raw` (same flag-parsing loop, `Option`-seeded, returns a
raw `config::Overrides` plus `program`/`guest_args` separately -- those
two are never config-file-settable) and `resolve` (fills every unset
field with the real built-in default, producing the `Options` `run`
already consumed). `parse_args` itself becomes a thin
`parse_args_raw` + `resolve` wrapper, marked `#[cfg(test)]` --
preserved byte-for-byte so every one of the ~30 pre-existing
`parse_args`-based tests needed zero changes. `main()` now: calls
`parse_args_raw` (so `-h`/`--help` and any CLI parse error still
short-circuit before config files are even touched), loads+merges
config-file overrides via `config::load_all`, merges CLI-over-files via
`config::merge`, then `resolve`s to the final `Options`.

**Verification**: new `config.rs` unit tests (grammar for every key,
comments/blanks, unknown key, every malformed-value case, repeated-
singular-key-last-wins, `merge`'s precedence and concatenation order)
-- deliberately no test mutates real `$HOME`/cwd or process-global env
vars (parallel-test-safety; `std::env::set_var` is unsafe as of the
current Rust edition). Manual end-to-end verification with real temp
`$HOME`/cwd `.volamos` files, using `fixtures/filetest` (real file
I/O) to prove: global-only config's `VOLUME=TEST:...` actually gets
used; a local `.volamos`'s `TEST:` entry wins over a conflicting
global one (checked by which host directory's `out.txt` actually got
created, not just program output); an explicit `-V` on the CLI wins
over both; a config-derived `STACK` value correctly flows into the
`--ram`/`check_ram_fits` machinery from the previous entry; a
malformed config file produces a clean `path:line: message` error
rather than crashing. `cargo build --all`/`test --all` (76 volamos-
crate tests, up from 59)/`clippy --all-targets -- -D warnings`/`fmt
--all -- --check` all clean; `mkdocs build --strict` clean after new
`userdocs/Configuration.md` (grammar/precedence/worked example) plus
cross-links from `index.md`/`CLI-Reference.md`/`Getting-Started.md`/
`Changelog.md`/README.md.

## Two-oracle comparison harness (volamos vs. `vamos`) in CI — 2026-08-19

Phase 4's three-oracle harness (volamos vs. `vamos` vs. real Kickstart)
stays blocked on AmiBake's OS 3.x-base milestone (unchanged from the
2026-08-18 decision) -- but the two-oracle *subset* (volamos vs.
`vamos` only) needs none of that: Simon's `ghcr.io/sidick/amiga-dev:1`
Docker image has `vamos` 0.8.1 already installed and ROM-free (same
HLE approach as volamos), so it can run against volamos's own
committed `fixtures/` in CI today. The real Workbench 3.1.4 `C:`
corpus stays local/opt-in only, per its existing licensing note --
unaffected by this.

Scoped by hand first (pulling the image, running every candidate
fixture against `vamos -q`) before writing any harness code:

- **`hello`/`recurse` excluded from the corpus** -- `hello` uses a
  Phase-1-only convention (runtime pre-loads A6 with a fake dos.library
  base, no real `OpenLibrary`), not valid real-AmigaOS-startup input
  (`vamos` crashes on it with `InvalidMemoryAccessError`, correctly, on
  bogus input). `recurse` deliberately trips volamos's own
  stack-overflow guard, which `vamos` has no equivalent of -- no shared
  expected output to diff.
- **`echoargs`/`filetest`/`systest` match exactly** once `vamos -q`
  quiets its own diagnostic logging (the `CloseLibrary`-never-called
  warnings on these fixtures are a deliberate fixture simplification,
  not a bug -- `-q` is the correct fix, not text-scrubbing).
- **`dirtest` matches in content, not line order** -- real AmigaOS
  directory order isn't guaranteed sorted, and this differs between
  host filesystems (macOS vs. the Linux container); the harness sorts
  both sides' output for this one fixture specifically.
- **Two real, unexplained divergences found and filed**: issue #6
  (`exectest`'s step 9 -- `CheckSignal(1<<5)` after
  `SetSignal(1<<5,1<<5)` doesn't return 32 under `vamos`) and issue #7
  (`runcmdtest` -- missing newline between the `RunCommand()`-nested
  program's own output and the parent's, under `vamos`). Neither is
  root-caused (which side matches real AmigaOS is genuinely open for
  both) -- that's deliberately out of scope here; standing up the
  harness that keeps finding this kind of thing is the point, not
  rushing a diagnosis while doing it.

New `tools/compare_vamos.py` (no dependencies, matching
`gen_lvos.py`/`ndk_verify.py`'s existing one-shot-tool convention):
runs each corpus fixture under both `<volamos-bin>` and `vamos -q`
(fresh temp `TEST:` host directory per run, never shared between the
two sides or between fixtures), compares stdout + exit code, and
prints PASS/KNOWN/FAIL per fixture -- `KNOWN` entries (issues #6/#7)
don't fail the run; anything untracked does. New `compare` job in
`.github/workflows/ci.yml`: `container: ghcr.io/sidick/amiga-dev:1`
(no Rust preinstalled there, so `dtolnay/rust-toolchain@stable` same
as the `test` job), builds volamos release, runs the script.

**Verification**: ran the script by hand inside the pulled image first
(installing Rust into a bind-mounted checkout, matching what CI does)
-- confirmed the PASS/KNOWN/FAIL summary and exit code 0 for the real
corpus, then deliberately dropped the `exectest` `KNOWN_DIVERGENCES`
entry to confirm the FAIL path/diff output/exit code 1 also work
before trusting the PASS path. No `volamos`/`volamos-core` source
changes in this piece -- new script + CI job only, so `cargo build/
test/clippy/fmt` are unaffected (still verified clean).

## RunCommand: verbatim argptr/argsize passthrough (fixes issue #7) — 2026-08-19

Root-caused the harness's `runcmdtest` divergence (see above): it
turned out to be a real volamos bug, not a `vamos` quirk. The AmigaDOS
Manual (RKRM) is explicit about `RunCommand(seglist, stacksize,
argptr, argsize)`: "the CPU register a0 is loaded with argptr and
register d0 is filled with argsize" -- the caller's exact argument
buffer, passed through **verbatim**, no reformatting at all. volamos's
`run_command_handler` (`crates/volamos-core/src/dosseg.rs`) was
instead decoding the buffer as UTF-8, splitting it on whitespace, and
running the result through the *ordinary* CLI-startup path
(`Runtime::new`'s `args.join(" ")` + trailing `'\n'`) -- correct for
`System()`/`Execute()` (which really do synthesize a normal command
line from separate arguments) but wrong for `RunCommand`.

Fix: new `StartConfig::raw_command_line: Option<Vec<u8>>`
(`crates/volamos-core/src/dispatch.rs`) bypasses the args-joining
entirely when set -- `Runtime::new` writes those exact bytes (still
followed by the usual one defensive `NUL`, same as the args-based
path). `SystemRequest` gained a matching `raw_args: Option<Vec<u8>>`
field (`None` for `System()`/`Execute()`); `run_command_handler`/
`DosState::run_command`/`resolve_and_run_command` now thread the raw
`param_bytes` straight through instead of pre-splitting them into
`Vec<String>` (a whitespace-split copy is still derived for
`SystemRequest::args`/`command_line`, purely for a runner that wants
to log/display them -- it no longer has any bearing on what the
nested program actually receives). `crates/volamos/src/main.rs`'s
`run_nested_program` gained a `raw_args: Option<&[u8]>` parameter,
threaded from `req.raw_args`.

Deliberately did **not** touch `fixtures/runcmdtest.s`'s param buffer
(still the un-terminated 7-byte `"run cmd"`, no fixture regeneration
needed) -- the point was to verify the fix against `vamos` directly:
after the change, `tools/compare_vamos.py`'s `runcmdtest` entry went
from a tracked `KNOWN` divergence straight to `PASS` (byte-identical
output against `vamos` in `ghcr.io/sidick/amiga-dev:1`), which is
strong empirical confirmation of RKRM-conformance without needing to
change the fixture at all. Its `KNOWN_DIVERGENCES` entry removed;
issue #7 closed with the root-cause writeup.

**Scope note, filed as issue #8** (original 2026-08-19 text, superseded
below): real `RunCommand` doesn't create a new process at all -- it
overlays the *calling* process (same address space, stack swapped via
`StackSwap`, `pr_Arguments`/`pr_CIS` temporarily installed, all
reverted on return). volamos still routes `RunCommand` through the
same brand-new-`Runtime` nested-execution path as `System()`/
`Execute()` (`run_nested_program`), which is a reasonable
approximation but not the real overlay semantics -- researched but
deliberately deferred: true overlay needs `Runtime::run`'s dispatch
loop to support reentrantly invoking guest code and getting a return
value back, which it can't do today (a genuine architectural
extension, not a quick change), and nothing in the current corpus
needs the deeper fidelity yet (shared file-handle identity across the
overlay, `ReadArgs()` seeing `RunCommand`-supplied args specifically
via `pr_Arguments`/`pr_CIS`).

## RunCommand: real overlay via the trampoline primitive (fixes issues #8, #156) -- 2026-10-17

The "genuine architectural extension" the scope note above said
`RunCommand` needed turned out to already exist: `ContinuationStack::
trampoline` (added 2026-08-21 for `OpenLibrary`'s real-library `initFunc`/
`Open` vectors -- L3, two days after the note above) lets a handler run
an arbitrary guest subroutine and get control back, host-side, once it
returns, entirely through `Runtime::run`'s existing dispatch loop -- no
new CPU-reentrancy machinery needed after all.

`run_command_handler` (`dosseg.rs`) now does exactly what real
`RunCommand` does: resolves the entry point straight from `DosState::
seglists` (the already-`LoadSeg`'d, already-relocated bytes sitting in
*this* guest memory -- no re-read from disk, no separate `Runtime`/
`FlatMemory` at all), carves a stack region from the caller's own
`GuestHeap`, repoints `A7`/`tc_SPLower`/`tc_SPUpper`/`pr_Arguments`/
`DosState::cmdline` (saving the old values), loads `A0`/`D0` with the
caller's `argptr`/`argsize` verbatim, and `trampoline`s to the entry
point. The continuation (run once the invoked command's own final `rts`
returns) reads `D0` as the exit code, restores every saved field, frees
the stack region, and writes the exit code back for `RunCommand`'s own
caller.

Concretely motivating issue (#156): the newlib FPCR/FPSR-inheritance
test (`AmigaPorts/newlib-cygwin#13`) needs the invoked command to
inherit whatever the caller left in `FPCR`/`FPSR`, and to leave its own
writes behind for the caller to see afterward. Since `FPCR`/`FPSR` are
plain `CpuCore` fields nothing else in this codebase ever touches, simply
running the child on the *same* `cpu`/`mem` (instead of a fresh
`CpuCore` from a brand-new `Runtime`) gets this for free -- no separate
save/restore plumbing needed, confirmed by two new real-FPU-opcode unit
tests (`dosseg.rs`: `run_command_child_inherits_the_callers_fpcr`,
`run_command_child_writes_to_fpcr_propagate_back_to_the_caller`, both
driving `FMOVE.L #imm,FPCR`/`FMOVE.L FPCR,Dn` through the actual `m68k`
crate decoder on a `--cpu 68020 --fpu`-equivalent core).

Found along the way: `fixtures/runcmdtest.s`/`gen_runcmdtest.py` kept
the seglist `BPTR` in `D1` across the `RunCommand` call, relying on a
comment ("D1 still holds the seglist BPTR -- no library call in between
touched it") that was only ever true under the old, unrealistic
brand-new-`Runtime` implementation. Running the invoked command on the
*same* CPU means its own compiled code (an ordinary standalone
executable, with no reason to preserve anything for an invoker it
doesn't know exists) is free to clobber `D1` -- `fixtures/echoargs`'s own
`PutStr` call does exactly that. Fixed by saving `seg` on the stack
(`movem.l d1,-(a7)` / `movem.l (a7)+,d1`) across the call instead of in
any register -- matching real hardware, where no register at all is
safe across a real `RunCommand`.

`System()`/`Execute()` are unaffected -- they keep `run_nested_program`'s
brand-new-`Runtime` path unchanged, which is the real, correct behavior
for those two (they genuinely spawn independent processes on real
AmigaOS). `SystemRequest::raw_args`/`stack_size_override` (only ever set
by the old `RunCommand` path) and `DosState::run_command`/
`resolve_and_run_command` (superseded by `run_command_handler` doing the
work itself, since it needs `ctx.cpu`/`ctx.mem`/`ctx.continuations`
simultaneously, which a `DosState` method can't reach) were removed as
dead code rather than left behind.

**Verification**: added `raw_command_line_bypasses_args_joining_and_newline_appending`
(`dispatch.rs`) as a focused unit test; fixed the one existing e2e
test (`runcmdtest_e2e.rs`) that had asserted the old (incorrect)
`"run cmd\n"` output. Full `cargo build/test/clippy -D warnings/fmt
--check` clean (537 volamos-core tests, up from 536). Re-ran
`tools/compare_vamos.py` inside the Docker image after the fix --
`runcmdtest` now `PASS`, only `exectest` (issue #6, still open,
unrelated) remains `KNOWN`.

**Also noted this session**: Simon's AmiBake has reached its M8
(OS 3.x-base) milestone -- the blocker the "Phase 4 external tools"
decision (above) named for the real-Kickstart column is now cleared.
Phase 4's three-oracle harness (this session only built the
`vamos`-only two-oracle subset) is worth revisiting properly now
rather than staying deferred; not started as part of this entry --
flagging the status change for the next time Phase 4 itself is picked
up.

## Phase 4 scoping: AmiBake is ready, all three oracles demonstrated live — 2026-08-19

Followed up on the AmiBake M8 update (above) by actually looking at
`~/src/amibake` rather than just noting its milestone status. Findings:

- **`recipes/os3.1.4` + `manifests/os314.toml` already exist and
  build cleanly** against Simon's real Hyperion media
  (`assets/hyperion/AmigaOS-3.1.4-A500_A600_A2000.zip`, already
  present, never committed): `amibake build manifests/os314.toml
  --assets assets` produces `os314.hdf`, a `os314/` host directory
  tree, `os314.copperline.toml`, and `os314-amiberry.uae` in seconds.
- **The `dir` output is immediately usable as volamos's own real-world
  test corpus** — exactly the "real Workbench 3.1.4 `C:` commands"
  corpus this project decided on 2026-08-18 but hadn't actually run
  against yet. `os314/C/` has the real 51 Hyperion `C:` binaries (List,
  Copy, Delete, CPU, Sort, ...) plus one `.uaem` sidecar per file —
  and those sidecars are the *exact* format `crates/volamos-core/src/
  dosmeta.rs` already implements (its own doc even says it was
  "checked against real captured Copperline `.uaem` output" — this is
  that same output, just produced by AmiBake's extraction instead of a
  live Copperline capture).
- **Verified live, all three oracles, using this exact corpus:**
  1. **volamos**: `volamos -V SYS:<os314 dir> <os314 dir>/C/List
     SYS:C` — ran the genuine Hyperion `List` binary, produced a
     correctly-formatted real directory listing with real protection
     bits (`--p-rwed`), first try.
  2. **`vamos`**: covered by the two-oracle harness above (different
     corpus, same principle — this session didn't re-run `vamos`
     against the AmiBake corpus specifically, but nothing about it
     would behave differently).
  3. **Real Kickstart via Copperline**: `copperline --model A1200
     --cpu 68020 --fast 8M "<KS 3.1 r40.68 ROM>" --run <os314 dir>/C/
     List --control :0 --control-info ... --noaudio --windowed`
     (the exact recipe from the Copperline ground-truth memory) booted
     straight into the real `List` binary and produced a real
     AmigaDOS listing on real Kickstart 3.1 (40.68) -- confirmed via
     `capture.screenshot`.
  The genuine V40 ROM Phase 4's own decision pinned as the baseline
  (not just V46/3.1.4's own ROM) is already on hand for this too:
  `/Users/simond/src/external/Copperline/test-assets/Kickstart v3.1
  r40.68 (1993)(Commodore)(A4000).rom`.

**Not started**: an actual three-way comparison harness (extending
`tools/compare_vamos.py`'s pattern, or a new script, to add a
Copperline `--run`+CCP-driven third column and normalize its output
against the other two -- Copperline's `--run` mode has no built-in
"program exited, here's stdout" signal the way a native process does,
so completion detection needs a CCP-driven poll/breakpoint strategy,
not just a subprocess wait), CI wiring (this corpus is real
Hyperion-copyrighted media under `assets/`, same never-commit
constraint as everywhere else this project touches real Amiga
media -- stays local/opt-in, same as the existing empirical-corpus
decision), and doc updates. This entry is scoping/verification only,
done in response to Simon's "start looking at amibake for phase 4" --
next step is deciding how much of the actual harness to build and in
what order.

**Decided, 2026-08-19**: the full three-way comparison (the real-
Kickstart-via-Copperline column) stays **local-only, never CI** —
same reasoning as everywhere else real Hyperion-copyrighted media
touches this project (`docs/plan.md`'s own `REAL_ROM_B64`/empirical-
corpus notes). `tools/compare_vamos.py`'s existing two-oracle
(volamos vs. `vamos`) subset is the only piece that stays CI-eligible,
since it needs no proprietary media at all. A future, CI-safe
extension using AROS's own command-line equivalents (openly licensed,
buildable/committable, per the empirical-corpus decision's own
"follow-on" note) is a real idea for later, once the real three-way
harness exists and there's something to validate an AROS-based
substitute against — not started now. Bar for switching CI over to
it: not just "AROS commands exist" but volamos's results against the
AROS corpus agreeing with the other two oracles as reliably as it
already does against the real Hyperion corpus -- the AROS corpus is a
CI-safe *substitute* only once it's shown to carry the same signal,
not assumed to by default.

## First local three-way harness (`tools/compare_three_way.py`) — 2026-08-19

Built the actual local-only harness the two entries above scoped.
**Never wired into CI, never will be** -- imports nothing from this
repo's own CI config, takes `--corpus`/`--rom` as explicit local paths
(an AmiBake-built `os3.1.4` directory and a real Kickstart ROM,
neither ever fetched or committed by the script itself).

**How the Copperline column captures output**: `--run` has no
redirect-to-file mechanism (that's a Shell feature, applied before a
program starts; `--run`'s generated boot script just launches the
target directly) and the control protocol has no higher-level
"type this string" input primitive, only individual raw keystrokes --
both screen-scraping and keystroke injection would have worked but are
needlessly fragile for plain text. Simpler: copy the corpus into a
scratch dir, overwrite its own `S/Startup-Sequence` with one line
running the target command with output redirected to a file on that
same (host-visible, real `[[filesys]]` mount) volume plus a captured
`$RC` and a completion marker, boot Copperline pointed at the scratch
copy, and just poll the **host filesystem** for the result file to
appear -- no CCP screen-reading or memory access needed for completion
detection at all. Verified fast in practice: the deterministic unpaced
core means polling `run_until` past increasing emulated-second targets
resolves in real seconds, not proportional wall-clock time.

**Corpus scoping, and a real structural finding**: `vamos` doesn't
understand `.uaem` sidecars at all -- mounting the same corpus
directly, it lists them as ordinary Amiga files (102 entries instead
of 51 for `List SYS:C`) and falls back to host mtime/permissions for
dates and protection bits instead of the sidecar data. This isn't a
bug to normalize away; it's a structural difference in how the two
projects model AmigaOS metadata on a host filesystem. Simon's call:
two-way (volamos vs. Copperline) only for any corpus entry whose
output depends on dates/protection bits; each `CORPUS` entry now
declares which of the three engines it's actually meaningful to
compare across.

**Local `vamos` install gotcha found along the way**: plain
`pip install amitools` resolves the newest `machine68k` (0.4.1),
which is API-incompatible (`AttributeError: 'machine68k.Traps' object
has no attribute 'set_exc_func'`) -- `pip install 'amitools[vamos]'`
pins a compatible version (0.3.0, matching what
`ghcr.io/sidick/amiga-dev:1` has) automatically. Documented in the
script's own `--vamos` help text and module doc.

**Two more real, previously-unknown volamos bugs found running the
first corpus entry (`List SYS:C`) for real**, both filed rather than
fixed here (out of scope for "build the harness" itself, same
discipline as issues #6/#8 from earlier tonight):

- **#9**: `List` doesn't do AmigaDOS's `Today`/`Yesterday`
  relative-date substitution -- always prints the literal stored date;
  real `List` (confirmed against real Kickstart 3.1 40.68 via
  Copperline) substitutes the word when a file's date matches the
  guest's current day. Cosmetic, not urgent -- everything else about
  the listing (sizes, protection bits, filenames) was byte-identical
  between volamos and real Kickstart once this was set aside. This
  entry's own `KNOWN_DIVERGENCES`.
- **#10**: a real `MatchFirst`+`CurrentDir`+relative-`Open` bug, found
  chasing a second corpus entry (`Type` of a nested-path file) that
  turned out to be blocked by it rather than by `.uaem`/vamos issues:
  `Type SYS:C/Assign` (or any nested path) fails to open, while a
  top-level file opens fine. Trace shows `Type`'s real internal logic
  -- `MatchFirst` to resolve the argument (supporting wildcards),
  `CurrentDir` to the matched lock, then a **relative** `Open` of the
  bare matched filename -- fails at the `Open` step
  (`ERROR_OBJECT_NOT_FOUND`). Not root-caused further (worth checking
  `dosanchor.rs`/`doslock.rs`/`dosfile.rs` together, since `MatchFirst`
  and `CurrentDir`/relative-`Open` each work fine in isolation -- it's
  specifically their composition that's broken); likely affects any
  real binary using this common idiom for a nested-path argument, not
  just `Type`, so worth prioritizing. The `Type`-based corpus entry
  this was chasing is deferred until #10 is fixed.

**Verified**: full run against the real corpus reports `list-c KNOWN`
(issue #9) and exits 0; manually confirmed the `FAIL` path still
reports and exits non-zero for an untracked mismatch; no leaked
Copperline processes after a run (the `finally: proc.kill()` cleanup
path). Corpus intentionally stays at one entry for now -- `Type`'s
addition is blocked on #10, and `Version`/`Avail`/`Date` need their
own configuration-alignment work first (noted inline in the script).

## Issue #9 closed: not a bug, a "now" mismatch — 2026-08-20

Investigated properly rather than implementing a fix for what turned
out not to be a defect. `List` isn't something volamos implements (the
real Hyperion binary's own machine code), and its `Today`/`Yesterday`
logic already works correctly everywhere it runs. Confirmed by direct
test (a file created seconds earlier still reports `01-Jan-78` under
volamos, exactly as `doslock.rs`'s `fill_fib` documents -- sidecar date
if present, else a fixed AmigaOS-epoch default, deliberately not host
mtime, per `dosmeta.rs`'s own non-determinism reasoning):
`crates/volamos-core/src/dosdate.rs`'s `DateStamp()` always uses the
real host clock (no override exists), while Copperline with no RTC
fitted (the default) boots at the same `01-Jan-78` epoch this corpus's
`.uaem` sidecars happen to be dated -- so each side's "now" genuinely
differs, and each side's `Today`/literal-date choice is correct
relative to its own clock.

Real fix was in the *harness*, not volamos: Copperline's `--rtc-time`
(confirmed via its docs -- "implies fitting" the battery clock, Unix
seconds or `"YYYY-MM-DD HH:MM[:SS]"`, deterministic/seeded rather than
host-mirroring, exactly the "freeze/fix virtual time" idea Phase 4's
own design notes already anticipated wanting) seeds the guest clock to
a fixed date far from 1978. `tools/compare_three_way.py`'s
`run_copperline` now always passes `--rtc-time` (a new `RTC_SEED`
module constant, `"2025-01-01 00:00:00"`, arbitrary beyond "not
1978"). With that, `list-c`'s divergence disappears at the source --
neither side's "now" matches the corpus's stored date, so neither
substitutes `Today`, and the entry now genuinely `PASS`es
(byte-identical) instead of needing `KNOWN_DIVERGENCES` tracking.
`KNOWN_DIVERGENCES` is empty again. Issue #9 closed with the full
writeup rather than left open as a real bug.

## Issue #10 fixed: CurrentDir must accept a lock on a file — 2026-08-20

Learned #9's lesson first: before assuming this was a real volamos
bug, checked it against real Kickstart 3.1 (40.68) via Copperline.
`Type SYS:C/Assign` succeeds there -- confirming this genuinely is a
volamos gap, not another misdiagnosis.

Root cause, two related pieces:

1. `crates/volamos-core/src/dosanchor.rs`'s `MatchFirst` non-wildcard
   case locks the matched object *itself* directly (`dos.lock(heap,
   mem, &pat_str, SHARED_LOCK)`) -- for `"SYS:C/Assign"`, a lock on the
   *file*, not its parent directory. Already correct, documented real
   `MatchFirst` behavior -- not what needed fixing.
2. `crates/volamos-core/src/doslock.rs`'s `current_dir()` rejected any
   non-directory lock with `ERROR_OBJECT_WRONG_TYPE`. But the AmigaDOS
   Manual explicitly documents `CurrentDir(lock)` accepting a lock on a
   plain *file* -- the idiom `CurrentDir(lock); Open("",
   MODE_OLDFILE)`, which it says "depends on the empty string
   describing the object locked by the current directory ..., even if
   this locked object turns out to be a file. This is a feature every
   AmigaDOS file system supports." Real `Type` goes one step further
   and passes the matched object's own bare name (not `""`) rather than
   empty string -- works for the same underlying reason: a plain file
   has nothing to search "inside" it, so a real filesystem's
   relative-lookup packet just returns the locked object itself
   regardless of what relative name was actually asked for.

Fix, two parts:
- `doslock.rs`'s `current_dir()` no longer rejects a file lock (removed
  the `is_dir()` check entirely).
- `vfs.rs`'s `resolve_with_amiga_path` gained the matching special
  case: for a truly relative path (`parsed.volume.is_none()` -- a bare
  `:` is deliberately excluded, since that always means "root of the
  current volume" regardless of cwd's directory-ness) whose cwd doesn't
  currently resolve to a directory, resolution short-circuits straight
  to the cwd's own resolution rather than trying to append the relative
  name onto a non-directory base (which could only ever fail -- there's
  nothing to descend into).

**Verification**: new unit tests --
`relative_lookup_against_a_file_cwd_resolves_to_that_same_file` and
`relative_lookup_against_a_bare_colon_ignores_a_file_cwd` (`vfs.rs`),
`current_dir_accepts_a_file_lock_and_relative_open_resolves_to_it`
(`doslock.rs`, exercising the exact real-world lock→CurrentDir→relative-
Open sequence). Verified against real Kickstart via Copperline: `Type
SYS:C/Assign`'s output is now **byte-for-byte identical** to real
hardware (confirmed via a direct diff, not just "both succeeded").
Added `type-s-shell-startup` to `tools/compare_three_way.py`'s corpus
as a permanent regression guard (a real text file, not the binary
`Assign` -- the harness's own Copperline output capture reads the
result as text, which a binary executable's raw bytes wouldn't
survive) -- now `PASS`es across all three engines. Re-ran
`compare_vamos.py` against the full existing fixture corpus (inside
`ghcr.io/sidick/amiga-dev:1`) to confirm this core `vfs.rs` change
didn't regress anything else -- still clean (only issue #6's own
tracked `exectest` divergence remains). Full `cargo build/test (540,
up from 537)/clippy -D warnings/fmt --check` clean.

## Windows build confirmed (docs only, not a code change) — 2026-08-20

Simon asked for Windows build docs; rather than repeat the earlier
"likely works, never tried" hedge, actually tried it. `rustup target
add x86_64-pc-windows-gnu` + `brew install mingw-w64` (the MSVC target
needs the real MSVC linker and can't cross-compile from macOS/Linux;
the GNU target's linker is just `mingw-w64`) + `cargo build --release
--target x86_64-pc-windows-gnu -p volamos` compiled cleanly and
produced a genuine `PE32+ executable (console) x86-64 ... for MS
Windows` (`file` confirms). Did **not** verify runtime behavior --
declined to install Wine for this (Simon's call, respected) -- so a
Windows build is now confirmed real at compile time, still unverified
at runtime. Documented honestly as such (not overclaiming "it works")
in `userdocs/Building-from-Source.md`'s "Cross-platform notes" (now
with real, copy-pasteable native-Windows and cross-compile recipes),
`userdocs/Installation.md`, and `README.md`'s "Platform support".
`mkdocs build --strict` re-verified clean.

## `m68k` crate bumped to `=0.11.0` (renovate) — 2026-08-20

The pre-1.0-churn risk the earlier dated notes above flagged finally
materialized: `renovate[bot]` opened and merged #11 bumping the exact
pin from `=0.10.14` to `=0.11.0` (a pre-1.0 minor bump, conventionally
treated as potentially breaking). Verified rather than trusted blindly:
`cargo build/test/clippy -D warnings/fmt --check` all clean locally (540
tests, unchanged pass count -- no source changes needed at all), and
the full CI run for the merge commit (both `test` matrix legs, the
`compare` two-oracle harness, `docs-build`) also green. No API break
surfaced for anything this runtime actually uses from the crate.

## Issue #6 resolved: fixtures/exectest had a real calling-convention bug — 2026-08-20

Root-caused, not just re-labeled. Bisected `exectest.s` against real
Kickstart 3.1 (Copperline) by truncating it section by section, real-
vasm-reassembling, and retesting after each cut (`vasmm68k_mot` is at
`/opt/amiga/bin/vasmm68k_mot`, not on `$PATH` by default) --
narrowed a genuine illegal-instruction crash (`ACPU_InstErr`,
`0x80000004`, per `/opt/amiga/m68k-amigaos/ndk-include/exec/alerts.h`)
down to the `GetTagData` call specifically. Root cause: the fixture
left `A6 = ExecBase` throughout and called `dos.library`/
`utility.library` functions with their base in `A3`/`A4` directly,
relying on volamos's trap dispatcher resolving purely from where a
`jsr` physically lands rather than any "current A6" notion (a real,
documented volamos simplification) -- but real `utility.library`'s
`GetTagData` internally depends on `A6` holding its own base for a
nested call of its own. Confirmed by saving/restoring `A6` around just
that one call in a scratch copy: fixed it on real hardware immediately.

This means the *original* #6 finding (volamos "exec ok" vs. vamos
"ERR"/exit 9 on `CheckSignal`) was comparing two implementations both
running technically-invalid guest code -- real hardware would have
crashed before ever reaching that check, so neither answer was
meaningful. Fixed `fixtures/exectest.s` (and the authoritative
`fixtures/gen_exectest.py` generator, which needed a new
`CodeBuilder.move_l_a_to_a` opcode helper in `fixtures/amiga_asm.py`
for `move.l A,A`) to always swap `A6` to the real target library base
immediately before every `jsr`, matching every other fixture's own
convention.

**With that fixed, re-ran the real three-way comparison**: real
Kickstart now runs `exectest` clean ("exec ok", exit 0) -- matching
volamos exactly. `vamos` *still* reports `ERR`/exit 9 on the corrected
fixture. So the real, now-confirmed conclusion is the opposite of what
#6 originally seemed to suggest: **volamos's `CheckSignal`/`SetSignal`
already matches real hardware; `vamos` is the one that diverges from
real AmigaOS here.** Nothing to fix in volamos itself. Updated
`tools/compare_vamos.py`'s `KNOWN_DIVERGENCES` entry to record this
confirmed diagnosis (still tracked, since `vamos` still disagrees, but
now correctly attributed) rather than leaving it as an open question.

**Verification**: `fixtures/exectest` regenerated via
`gen_exectest.py`, confirmed byte-different but behaviorally identical
to a fresh real-`vasm` build of the corrected `exectest.s` (both:
"exec ok"/exit 0 under volamos, under real Kickstart via Copperline,
and -- separately -- still `ERR`/exit 9 under `vamos`, confirming the
`vamos` divergence is real and unrelated to the calling-convention
fix). Full `cargo build/test (540)/clippy -D warnings/fmt --check`
clean; re-ran `compare_vamos.py` inside `ghcr.io/sidick/amiga-dev:1`
to confirm the harness still correctly reports `exectest` as `KNOWN`
(not a regression to `FAIL`) with the updated reason text.

## Issues #12/#13 resolved, `tools/compare_three_way.py` corpus extended to `Which`/`Eval`/`Sort`/`Search`/`Join` — 2026-08-21

Added `Which`/`Eval`/`Sort`/`Search`/`Join` to the local three-way
corpus. Manual runs against all three engines found two genuine
volamos bugs (filed as #12/#13) and two `vamos`-side divergences
(`Which`, `Sort` -- volamos already matches real Kickstart; not
tracked further, out of scope for this project).

**Issue #12 (`Eval` prints literal `%n`)**: `dos.library`'s
`VFWritef`/`FWritef` were aliased onto the same handler as `VFPrintf`
(`RawDoFmt`-style C-`printf` directives), on the assumption they're
"functionally identical" beyond the LVO name. Wrong -- per the RKRM,
`VFWritef` follows the older **BCPL `Writef`** directive grammar
(`%S`/`%T<w>`/`%C`/`%O<w>`/`%X<w>`/`%D<w>`/`%N`/`%U<w>`/`%*`/`%%`), is
not locale-patched, and is unrelated to `RawDoFmt`. Real `Eval`'s
default format is the literal `"%n"` (`%N` = unlimited-width signed
decimal); volamos's C-`printf` parser didn't recognize `n`/`N` as any
directive it understood, so it printed `%n` through unsubstituted.
Fixed by implementing a real `Writef` formatter
(`dosprintf::render_writef_format`) and giving `VFWritef` its own
handler. Confirmed empirically (not just from the RKRM's prose) that
directive letters are case-insensitive on real hardware -- both
`Eval`'s lowercase `%n` and a pre-existing test built from the real
`Which` binary's lowercase `%s` work; the less common directives
(`%C`/`%O`/`%X`/`%D`/`%U`/`%*`) are implemented from the RKRM's
description and well-known convention, not independently
disassembly-confirmed.

**Issue #13 (`Search` "Too many arguments")**: misdiagnosed at filing
time as a `ReadArgs` `/M` bug -- a targeted regression test confirmed
the core `/M`+trailing-`/A` borrow-from-tail parsing was already
correct. Disassembling the real `Search` binary
(`m68k-amigaos-objdump -b amiga -m m68k -D`, which works on real hunk
executables where `vobjdump` doesn't) found the real causes:
`cli_StandardInput` (offset 28 in the fake `CommandLineInterface`
struct) was never populated, so `Search`'s own template-selection
logic (comparing `Input()`/`Cli()->cli_StandardInput`/
`IsInteractive()`) always picked the wrong (short) template; `Cli()`
returned the raw, unconverted `pr_CLI` `BPTR` instead of a real
`BADDR`-converted pointer (per its documented
`struct CommandLineInterface *Cli(void)` prototype), so real compiled
code's direct, unshifted struct-field reads off it landed on garbage;
and, once those two were fixed, `dospattern.rs`'s own tokenized
pattern-encoding used self-invented byte values instead of the real
NDK `dos/dosasl.h` ones (`P_ANY = 0x80` for `#?`, `P_SINGLE = 0x81`
for `?`) -- fine for patterns volamos's own `ParsePattern`/
`MatchPattern` round-trip themselves, but wrong for `Search`, which
hard-codes a pre-tokenized `#?ALIAS#?`-style pattern as a compile-time
constant, bypassing `ParsePattern`'s LVO entirely. Fixed all three:
`exectask::create_current_task` now eagerly allocates the process's
`Input()` handle (moved earlier in `Runtime::new`) and writes it into
`cli_StandardInput`; `cli_handler` now converts with `addr_from_bptr`;
`dospattern.rs`'s token constants were renumbered to match the real,
confirmed `P_ANY`/`P_SINGLE` values (the real header is at
`/Users/simond/src/amiga-gcc/projects/NDK3.2/Include_H/dos/dosasl.h`).
Also fixed a related, if less severe, bug found along the way:
`IsInteractive(NULL)` read arbitrary guest memory near address 0
instead of returning `DOSFALSE` cleanly for a `NULL` `BPTR`.

**Verification**: both fixes confirmed byte-identical output and exit
code against real Kickstart 3.1 via Copperline (`Eval 2+2` -> `4`;
`Search SYS:S/Shell-Startup Alias` -> the two matching `Alias` lines,
line-numbered) -- `vamos` still diverges on both with its own,
separate, unrelated failures. Full `cargo build/test (541)/clippy -D
warnings/fmt --check` clean. `tools/compare_three_way.py`'s corpus now
has 7 entries (`list-c`, `type-s-shell-startup`, `which-list`,
`eval-2plus2`, `sort-shell-startup`, `search-shell-startup-alias`,
`join-shell-startup`), all passing locally.

## `tools/compare_three_way.py` corpus: `Copy`/`Rename` added — 2026-08-21

Added `copy-shell-startup` (`Copy SYS:S/Shell-Startup SYS:copied.txt`)
and `rename-shell-startup` (`Rename SYS:S/Shell-Startup
SYS:renamed.txt`), both using the existing `output_file` mechanism to
read the result back rather than comparing stdout. Manually verified
byte-identical content across volamos, `vamos`, and real Kickstart 3.1
via Copperline before wiring in -- clean 3-way passes, no known
divergences for either. Also doubles as a real-world regression guard
for the earlier Copy gap chain and the dospattern encoding rewrite
(real `Rename` reuses `ParsePattern`'s output buffer as a plain
`STRPTR`, per that entry). Corpus is now 9 entries; all passing
locally.

## Issue #14 fixed: `AnchorPath`'s `ap_Buf` wrongly included the device-name prefix; two more corpus entries — 2026-08-21

Manually verifying `Delete` before adding it to the corpus (same
discipline as every prior addition) found a real, new bug: `Delete
SYS:S/Shell-Startup` printed `SYS:SYS:S/Shell-Startup  Deleted` under
volamos vs. real Kickstart's `SYS:S/Shell-Startup  Deleted` (`vamos`
disagrees too, but with its own unrelated lowercase-folding quirk).
Disassembling the real `Delete` binary found the cause: it builds its
own device-name prefix by scanning the *original pattern text*, and
prints that separately, concatenated with `MatchNext`'s `ap_Buf`.
`ap_Buf` itself -- per the RKRM's own wording, "its complete
(**relative**) path" -- is supposed to hold the volume-*relative* path,
not the fully device-qualified one; volamos's `dosanchor.rs` was
writing the fully `VFS`-qualified path (device name included) into
`ap_Buf`, so any real caller building its own prefix separately (like
`Delete`) doubled it. Fixed with a new `strip_device_prefix` helper
applied in `write_match_result`; updated the one existing test that
had (wrongly) codified the old behavior as correct. Verified against
real Kickstart 3.1 via Copperline: byte-identical output after the
fix. Full `cargo build/test (541)/clippy -D warnings/fmt --check`
clean.

Added `delete-shell-startup` (verifies via `output_file` pointed at
the now-deleted path -- all three engines return the same "was never
written" placeholder once it's gone, doubling as a "deletion actually
happened" check) and `makedir-newdir` (silent on success either way;
manually confirmed the directory is actually created across all three
engines by hand, since `output_file` can't check directory presence).
Corpus is now 11 entries; all passing locally.

## Issue #15 fixed: `OpenLibrary` ignored full-path library names — 2026-08-21

Simon set up a real SAS/C 6.58 Amiga compiler toolchain at
`~/amiga/sasc` (own `.volamos`: `SC:`/`LIB:`/`INCLUDE:`/`CXXINCLUDE:`
volumes, `CPU=68020`) -- a new, real third-party corpus beyond
Workbench 3.1 `C:` commands. `grep`/`diff`/`lstat` run cleanly.
Running the actual compiler driver (`c/sc hello.c`) found a real bug:
`OpenLibrary("sc:libs/sc1.library", 0)` failed with "can't open" --
`open_library_common` (`dispatch.rs`) unconditionally prefixed every
non-ROM library name with `LIBS:`, even when the caller already
supplied a full device-qualified path. Per the NDK's own `exec.doc`
autodoc: *"A full path name for the library name is legitimate. For
example 'wp:libs/wp.library'."* -- explicitly documented, legitimate
behavior. Fixed: a name containing `:` now resolves as-is; only a bare
name gets the `LIBS:` prefix. Added a regression test
(`open_library_with_a_full_path_name_resolves_that_path_directly`).
Full `cargo build/test (542)/clippy -D warnings/fmt --check` clean.

With that fixed, `sc` now successfully opens `sc1.library`/
`sc2.library`/etc. and progresses to actually calling into them --
stopping cleanly at the first real call into `scspill.library` (a
SAS/C-internal register-spiller module) with volamos's standard
"unimplemented library call" diagnostic, not a crash. This surfaces
(doesn't fix -- out of scope for this fix) a known, much larger
limitation: volamos has no general mechanism to load and execute
arbitrary real disk-library code; any non-built-in library gets a fake
stub whose vectors trap on first real use. Getting `sc` to actually
compile something would need that solved first -- a real feature, not
a quick fix. Tracked as a standing scope question, not filed as an
issue (no proposed fix yet).

## Real disk-based `.library` loading and execution (issue #23, phases L1-L4) — 2026-08-21

Implemented the design from a dedicated planning pass (grounded in the
NDK/RKRM plus a byte-level inspection of the real `scspill.library`
from `~/amiga/sasc`): `OpenLibrary` can now genuinely `LoadSeg` a real
disk-based `RTF_AUTOINIT` library, run its actual `initFunc`/`Open`
vectors, and hand back a real jump table backed by relocated 68k code
-- not just the old fake-stub-that-traps-on-first-call. Built via
multi-agent orchestration (a planning pass, then delegated
implementation with independent review both from the orchestrator
itself and a separate review pass) rather than a single linear
session; recording the outcome here in the project's own voice per
usual.

**New module** `crates/volamos-core/src/execlib.rs`: `struct Resident`
(romtag) scanning over a loaded seglist (self-pointing `RTC_MATCHWORD`
`$4AFC` check), `AUTOINIT` table reading (both real vector-table
encodings -- absolute pointers and word displacements), a Rust
reimplementation of real exec's `MakeLibrary` (real `JMP abs.l` jump
table + `struct Library` header on the guest heap), and the
open/close state machine.

**The hardest piece, in `dispatch.rs`**: a library's `initFunc`/Open/
Close vectors are real 68k code that may themselves make library
calls, but `Runtime::run`'s dispatch loop isn't reentrant (the same
limitation `execfmt.rs`'s `RawDoFmt` `PutChProc` stepping and
`Supervisor` already had to work around by *not* supporting nested
calls). Solved with a **trampoline/continuation primitive**
(`ContinuationStack`): a handler pushes a fixed stub address plus a
guest subroutine's entry point onto the guest stack and a host-side
closure onto its own pending stack, then returns -- the *ordinary*
post-dispatch `rts` in the main loop naturally "returns into" the
guest subroutine, which runs natively (any library calls it makes
dispatch through the normal loop, no new machinery needed), and its
own final `rts` traps back to the stub, popping and running the
pending closure. One stub address, one slot, arbitrary phases and
nesting -- the mechanism this project's own `RunCommand`-overlay
scope note (issue #8) flagged as needing "a genuine architectural
extension" turned out to have a solution that doesn't require true
CPU reentrancy after all.

**Staged and verified**: L1 (mechanics, inert) -> L2 (trampoline,
tested standalone with a nested-library-call case `RawDoFmt`/
`Supervisor` explicitly can't support) -> L3 (wired into `OpenLibrary`
-- committed `fixtures/testlib.s`/`fixtures/libcall.s`, a hand-written
real AUTOINIT library and CLI client, dual-build convention;
milestone: a real library's four standard vectors load and run
end-to-end, and the *real* `scspill.library` now genuinely
initializes) -> L4 (`CloseLibrary` via the real Close vector,
delayed-expunge unload, zero-leak verified). L5 (real `sc hello.c`
compilation) and L6 (broader real-library corpus) deliberately not
attempted -- open-ended gap-chases for a follow-up session, not this
one. `.device` support stays out of scope (shares the Resident/
`MakeLibrary` mechanics but needs `DoIO`/`BeginIO` reworked around
real `IORequest` semantics -- a distinct problem).

**Review found two minor issues, both fixed**: `LibraryTable::
register`'s slot-count assert checked against `FAKE_LIB_SLOT` rather
than the lower `CONTINUATION_SLOT` (an implausibly large run of
registrations could otherwise eventually collide with the trampoline
stub's own slot -- not reachable at current handler counts, but a
real bug in the bound); and a stale comment in `libcall.s` left over
from before L4 landed. No correctness bugs found in the trampoline
mechanism, ABI/struct-layout facts, or fixture register discipline
(every register held across a `jsr` in the new fixtures is
callee-saved, the exact class of bug `exectest.s` was bitten by
earlier this project).

**Verification**: `cargo build/test (683, up from 542)/clippy -D
warnings/fmt --check` clean; a real Workbench 3.1.4 binary (`C:List`)
confirmed to produce byte-identical output before and after this work
(no regression to existing behavior).

**Next steps for a human-driven session**: L5 (drive `sc hello.c`
under the real SAS/C install, chasing whatever gap chain
`scspill.library`'s own real code hits next), a three-way-harness
corpus entry for `testlib`/`libcall` under real Kickstart via
Copperline (the fixtures are real-hardware-ABI-clean specifically to
enable this), and L6's broader real-library corpus pass.

## Issue #24 fixed: packet-level file I/O -- the real SAS/C compiler now compiles C under volamos — 2026-08-21

The L5 milestone, reached: `sc hello.c` under the `~/amiga/sasc`
config now compiles to completion (exit 0) and the produced `hello.o`
is **byte-identical to the one real Kickstart 3.1 produces** for the
same source (compared against a kept Copperline-run output --
deterministic object bytes being a far stronger signal than matching
stdout).

**The investigation** (recorded in full on issue #24, methodology
worth reusing): the `WaitPort` deadlock went through three wrong
hypotheses -- "needs real multi-tasking" (disproven: no
`CreateTask`/`CreateProc` anywhere in any engine's trace),
"`AllocSignal` returns a different bit" (disproven: `vamos`'s own
`AllocSignal` turned out to be an unimplemented return-0 stub, ruling
it out as an oracle; and real Kickstart, whose `AllocSignal` is
genuinely correct like volamos's, also avoids the deadlock -- proven
by standing up a full multi-volume SAS/C environment under Copperline
and watching real hardware compile successfully), and "a flag byte in
`sc1.library` gates the `WaitPort` path" (half-right: interactive
Copperline tracing -- `run_until {pc}` at computed addresses, locating
`sc1.library`'s unlabeled runtime hunk base by catching its one
`PutMsg` call site's return address on the stack -- showed the gate
byte identical between volamos and real hardware). The actual smoking
gun came from one-shot volamos-side instrumentation: **`sc1`'s
`PutMsg` was targeting port `0x0`**, traced to `fh_Type` (offset 8 of
`struct FileHandle`) -- confirmed by matching the traced structure
address exactly against `Open("hello.c")`'s returned handle.

**Root cause**: real programs genuinely bypass `Read()`/`Write()` and
speak the DOS packet protocol by hand -- read `fh_Type` (the handler
process's `MsgPort`, which real `Open()` always populates), build a
`StandardPacket`, `PutMsg` it, `WaitPort`/`GetMsg` the reply.
volamos's `FileHandle`s left `fh_Type` zeroed, so `sc1.library`'s
first source-file read sent its packet to a NULL port and waited
forever for a reply that couldn't come.

**The fix** (`dosfile.rs`/`dospkt.rs`/`execlist.rs`): a lazily-created
host-serviced filesystem handler `MsgPort` that every non-`NIL:`
handle's `fh_Type` now names (`NIL:` keeps `fh_Type = 0`, the real
"no handler process" convention); `fh_Arg1` now holds the handle's own
guest address (the real "handler's private identifier, echoed back as
`dp_Arg1`" convention -- previously an unused debug counter); and
`PutMsg` to that port routes to `dospkt::handle_fs_packet`, which
services `ACTION_READ`/`ACTION_WRITE`/`ACTION_SEEK`/`ACTION_END`
against the same `DosState` backing the wrapper LVOs use, then replies
`ReplyPkt`-style (fill `dp_Res1`/`dp_Res2`, send the message to
`dp_Port` -- per the RKRM, `mn_ReplyPort` is explicitly not part of
the packet protocol). Servicing synchronously inside `PutMsg` means
the reply is already queued when the client's `GetMsg` runs, so its
`WaitPort` fallback never needs to block -- the same structure
`vamos`'s working implementation uses (verified against its
`FileManager.fs_put_msg` source). Unknown actions reply `dp_Res1 = -1`
/ `ERROR_ACTION_NOT_KNOWN` per the documented handler convention
("-1 -- *and not 0*", RKRM `packet-documentation.md`).

**Verification**: two new e2e tests drive the exact `sc1` idiom (raw
`PutMsg`/`GetMsg` of a hand-built packet from guest code) plus unit
tests for the new handle fields; 591 tests, clippy `-D warnings`, fmt
all clean; all 11 `compare_three_way.py` corpus entries still pass;
and the headline check above -- `hello.o` byte-identical to real
hardware's.

## Issue #17 implemented: `PROGDIR:` — 2026-08-21

`PROGDIR:` was entirely unimplemented (`pr_HomeDir` always zeroed).
Real AmigaOS sets `pr_HomeDir` to a lock on the directory the running
program was loaded from, resolved via a `PROGDIR:` pseudo-assign --
but volamos's `<program>` argument is a host path, resolved directly
against the host filesystem, not through the `Vfs` at all, so there
was no existing route from "the binary's own directory" back to an
Amiga path.

**New**: `Vfs::amiga_path_for_host_dir` (a reverse lookup: the
longest-matching configured volume root wins, so a nested volume
isn't mis-attributed to a broader one that also contains it) --
`crates/volamos/src/main.rs` calls the new `Runtime::set_program_dir`
once, right after `set_vfs`, for both the top-level run and every
nested `System()`/`Execute()`/`RunCommand()`. If the reverse lookup
succeeds, it locks the resulting Amiga path (reusing the ordinary
`Lock()` path, so `CurrentDir(GetProgramDir())` -- which needs a real
`Vfs`-resolvable `amiga_path` on the lock, like every other lock in
this runtime -- works too), writes it into `pr_HomeDir`
(`exectask::PR_HOMEDIR_OFFSET`, offset 188), and installs `PROGDIR:`
as an ordinary `Vfs` assign (confirmed harmless: `LockDosList`/
`NextDosEntry` never enumerate assigns at all, so this doesn't leak
into a `List DEVS:`-style scan, matching PROGDIR's real "pseudo-
assign, not a real DosList entry" status for free). If the binary's
directory isn't under any configured volume, this is a clean no-op --
`pr_HomeDir` stays `0`, `PROGDIR:` stays unresolvable, matching real
AmigaOS's own "no home directory exists" case for resident/ROM
commands, just reached by a host-invocation-specific route instead.
Also implemented `GetProgramDir()`/`SetProgramDir()` (the documented
accessors) -- the latter also repoints the `PROGDIR:` assign, per the
RKRM, not just the raw field.

**Verification**: `List PROGDIR:` from a binary running out of `SYS:C`
now prints all 51 files, matching real Kickstart 3.1 via Copperline
exactly (`vamos` doesn't implement `PROGDIR:` either, for context --
`ERROR_OBJECT_NOT_FOUND`). 8 new unit/e2e tests; 599 tests, clippy
`-D warnings`, fmt clean; all 11 `compare_three_way.py` entries still
pass; `sc hello.c` still produces the byte-identical `hello.o`.

## Phase 5 (issue #18) implemented: JIT enablement, as a runtime flag not a cargo feature — 2026-08-21

Scoped first (see issue #18's comments): the `m68k` crate 0.11.0's
`CpuCore::run_batch` is *always* compiled in (no `#[cfg(feature =
"jit")]` gate on the method itself) -- the crate's own `jit` Cargo
feature only gates whether `trace_jit.rs`'s Cranelift native-code
backend is linked; `run_batch`'s trap surfacing (`BatchExit`) already
matches this runtime's `StopReason`/`TrapKind` one-for-one. That
changed the plan from "add a volamos-core cargo feature" to something
better-fitting this project's own convention (every other CPU-shape
knob -- `--cpu`, `--fpu`, `--ram` -- is a single binary's runtime
flag, never a separate build): `volamos-core` now always depends on
`m68k` with `features = ["jit"]` (Cranelift and its Wasmtime-derived
deps always linked), and a new `M68kCpu::jit: bool` field (default
`false`, set via `--jit`/`--no-jit`/`JIT=` config key, mirroring
`--fpu`) picks at runtime between the plain step loop and
`run_batch`, inside a single (no longer `cfg`-gated)
`M68kCpu::run` override -- see `backend.rs`. `FlatMemory` also grew a
real `AddressBus::fast_mem` impl (its `Vec<u8>` backing store is
already side-effect-free end to end, exactly the contract `fast_mem`
needs).

**Baseline measured first** (per the plan's own precedent of never
committing to a perf change without a number): `sc hello.c` -- the
default smoke-test fixture -- was too trivial (~0.03s) to say anything
useful, so `~/amiga/sasc/extras/guiprof/guiprof.c` (577 lines, real
prototyped code, part of the shipped SAS/C SDK) was used instead:
~9.2s wall / ~3.1s user CPU under the interpreter, every run.

**Verification**: `--jit` produces a byte-identical `guiprof.o` (and
byte-identical `hello.o`) to the interpreter -- confirmed by `cmp`, not
just diffed stdout. CPU time dropped ~25% (3.1s -> 2.3s user), but
wall-clock barely moved (9.2s -> ~8.5s): most of `sc`'s wall time isn't
CPU-bound at all, matching the up-front feasibility read that this
runtime's heavy trap-dispatch overhead (every AmigaOS library call
exits to Rust) limits how much a batch/trace JIT can help -- the win
scales with how CPU-bound the guest program's *own* work is, not with
how many library calls it makes. New `tools/compare_jit.py` (no
external oracle needed -- `--jit` only changes *how* volamos executes
guest code, never what it computes, so any diff between the two modes
on the existing fixture corpus is a real bug) wired into CI's
`compare` job alongside the existing `compare_vamos.py` step. 601
volamos-core tests (2 new: a DBRA backward-branch-loop parity test
comparing interpreter vs. `--jit` register/PC state exactly, plus a
`PcOutOfBounds`-under-jit test) + 3 new volamos CLI tests (`--jit`
flag parsing) + 1 new config-file test, all passing; clippy
`-D warnings` and fmt clean; `mkdocs build --strict` clean
(`CLI-Reference.md`/`Configuration.md` updated with the real benchmark
numbers above).

## Phase 6 (issue #19) implemented: multi-arch static container image — 2026-08-21

New `Dockerfile`: `rust:alpine` builder stage -> `gcr.io/distroless/
static-debian12:nonroot` final stage. Alpine's default Rust target is
already `*-unknown-linux-musl` for whatever platform buildx assigns the
stage to, and musl targets statically link libc by default, so no
`--target`/cross-linker setup was needed at all -- each platform's
build stage just compiles natively for itself (under QEMU emulation
when that platform isn't the CI runner's own). Considered cross-
compiling from a single native builder stage instead (avoids QEMU
entirely), but it needs a real cross-linker toolchain `rust:alpine`
doesn't ship (would mean switching to something like `messense/
rust-musl-cross` plus a per-arch `docker build` + `buildx imagetools
create` to stitch a manifest) -- deferred as unnecessary complexity for
a tag-triggered publish job; simple QEMU-per-platform is what's
shipped. distroless `static-debian12:nonroot` over plain `scratch`
buys a nonroot user (UID 65532) for near-zero size cost.

**Verified both target architectures locally** (Docker Desktop on
Apple Silicon, `--platform linux/arm64` native + `linux/amd64` via
Rosetta/QEMU emulation): the project's own fixture corpus
(echoargs/filetest/dirtest/exectest/systest/runcmdtest) runs correctly
in both, including real file writes under the nonroot user against a
mounted volume and a nested `System()`/`RunCommand()` child process.
**Then the real behavioral bar** the issue asked for (not just a smoke
test): the real SAS/C 6.58 compiler, run *inside* both containers
against `~/amiga/sasc/hello.c`, produces a `hello.o` byte-identical
(via `cmp`) to the native host build -- on both `linux/arm64` and
`linux/amd64`. (SAS/C itself is licensed and never vendored into this
repo or CI -- see `fixtures/README.md` -- so this compiler-level check
stays a local, hand-run verification, same established split as
`compare_three_way.py`.)

**CI**: new `docker` job in `.github/workflows/ci.yml`, split so the
expensive/side-effecting parts only run on a real `v*` tag push: every
push/PR builds a runner-native single-platform image and validates it
behaviorally via new `tools/compare_docker.py` (diffs the fixture
corpus's output between the native binary and `docker run
<image>` -- no external oracle needed, since the container can only
regress *how* volamos runs, not what a fixture is supposed to output);
only on a tag does it additionally build+push the real
`linux/amd64,linux/arm64` multi-arch manifest to `ghcr.io/sidick/
volamos`, using the workflow's own `GITHUB_TOKEN` (no new secret
needed for same-repo GHCR publishing). Filed issue #25 as an explicit
follow-up (standalone per-arch binary zips on the GitHub Release, for
users who don't want Docker) rather than folding it into this scope.

## Issue #16 implemented: program-directory `.volamos` + config-file-relative paths — 2026-09-11

Config precedence gains a third file source, per the issue's decided
design: `CLI > ./.volamos (cwd) > <program-dir>/.volamos > ~/.volamos
> built-in default`. The new source is the `.volamos` in the launched
binary's own containing directory, so a toolchain installation (the
motivating case: SAS/C's multi-volume `SC:`/`LIB:`/`INCLUDE:` layout)
is self-contained and invocable from any cwd. A bare `<program>` name
with no directory part contributes no separate source (its directory
*is* the cwd, already covered at higher precedence), and the same
physical file named by two sources (cwd == program dir, or either ==
`$HOME`) is loaded once at its highest precedence, compared by
canonicalized path -- this dedup also fixes the pre-existing
double-load when cwd == `$HOME`, which used to duplicate `VOLUME`/
`ASSIGN` entries harmlessly-but-uglily through the concatenating
merge.

**Behavior change** (issue comment's uniform-rule decision): relative
`VOLUME`/`AUTO_ASSIGN` host paths in *every* config file now resolve
against the file's own directory (`config::load` re-anchors them right
after parse), not the process cwd. CLI-supplied relative paths are
untouched. For `./.volamos` the two rules coincide; for `~/.volamos`
they differ, flagged in the user-facing changelog.

**Implementation**: `config.rs` only -- `program_dir_path`,
`anchor_relative_host_paths`, and `load_all` (now taking `<program>`)
delegating to an environment-free `load_candidates` core so the
three-layer precedence and dedup are directly unit-testable with temp
files, no `$HOME`/cwd manipulation. The existing `merge` chain is
reused unchanged, exactly as the issue's notes predicted. 7 new tests
(precedence sandwich, dedup, anchoring, bare-name case); help text,
`config.rs`/`main.rs` module docs, and the userdocs Configuration page
updated.

## Issue #43 implemented: built-in standard-volume defaults (SYS:/RAM: and their assigns), lazy directory creation — 2026-09-11

Filed after a user report (`volamos dos_examine_gcc sys:` -> `can't
Lock(): 'sys:'`) turned out to be correct behavior for zero `-V` flags,
but surprising precisely because vamos auto-creates `sys:` (via a
`system:?create` volume plus a `sys:system:` assign,
`amitools/vamos/path/mgr.py`) with zero config. Rather than copying
vamos's broader auto-assign machinery (which makes *any* name resolve
somewhere, silently hiding a typo'd volume), this installs a curated
set of exactly the names real AmigaOS itself defines -- `SYS:`, `RAM:`,
and the standard `C:`/`S:`/`LIBS:`/`DEVS:`/`ENVARC:`/`T:`/`ENV:`
assigns onto them -- expressed as a fourth, lowest-precedence
`Overrides` layer under #16's chain (`CLI > cwd file > program-dir file
> global file > built-in defaults`).

**Lazy, not eager**: `crate::config::built_in_defaults` does zero I/O
itself -- it only *names* paths (including deciding `RAM:`'s unique
per-process temp directory up front, since that decision has to happen
exactly once regardless of whether the guest ever uses it). The actual
`mkdir_all` happens inside `volamos_core::vfs::Vfs::lookup_volume`,
triggered on the very first real resolve against a
`VfsConfig::lazy_volumes` entry -- so `volamos hello` (a program that
never touches the filesystem) leaves `~/.volamos.d` untouched,
empirically verified with a fake `$HOME`. Getting this right needed
splitting `lookup_volume` into a pure `lookup_volume_path` (used by cwd
validation in `Vfs::new`/`set_cwd`, which must not eagerly create a
directory just because the *default* cwd happens to be `SYS:`) and the
side-effecting `lookup_volume` (used by real path resolution via
`assign_targets`) -- an easy trap to fall into, since `Vfs::new`'s own
cwd-soundness check routes through the same volume-lookup code as
everything else.

**Companion subdirectories**: a freshly-created, empty `SYS:` has none
of the subdirectories its own standard assigns (`C:` -> `SYS:C`, etc.)
expect to find inside it -- `LazyVolume` bundles a root with a fixed
set of companion paths created alongside it in one shot, so `Lock("C:")`
against a brand-new `SYS:` doesn't fail on a missing `SYS:C`. Same
mechanism gives `RAM:` its `T`/`env` subdirectories.

**Override-shadowing falls out for free**: `LazyVolume`/lazy-creation
match by *exact host path*, not by volume name, and `config::merge`'s
existing "higher ++ lower, first-match-wins" semantics mean a user's
own `-V SYS:~/amiga/wb31` is what `lookup_volume` actually returns --
the default entry (further down the `Vec`) is never even consulted, so
it's neither auto-created into nor (for `RAM:`) ever wrongly treated as
ephemeral cleanup fodder.

**Ephemeral cleanup is deliberately not a `Drop` impl**: a nested
`System()`/`Execute()` run builds its own `Vfs` from a *cloned*
`VfsConfig` naming the same `RAM:` path (correct -- nested guests share
`RAM:`, matching real single-machine semantics), so an early `Drop`
when that nested `Vfs` goes out of scope would delete the directory out
from under the still-running parent. Cleanup is instead
`main.rs`'s own explicit job, once, right after the top-level `run()`
call returns and before `std::process::exit` (which skips pending
destructors entirely, so a scope-guard `Drop` wouldn't have fired in
time anyway).

**`RAM:` uniqueness**: pid + a nanosecond timestamp (no new
dependency), matching vamos's own `tempfile.mkdtemp`-based approach for
the identical concurrent-instance-safety reason (a fixed/shared `RAM:`
would let one instance's normal-exit cleanup delete a sibling's live
files).

New: `volamos_core::vfs::LazyVolume`, `VfsConfig::lazy_volumes`;
`crate::config::built_in_defaults`/`default_volumes_dir`/
`unique_ram_dir`; `--defaults`/`--no-defaults`/`--volumes-dir` CLI
flags and `DEFAULTS`/`VOLUMES_DIR` config keys. 4 new `vfs.rs` unit
tests (root creation, companions, idempotency, override-shadowing), 1
full-trap-dispatch end-to-end test in `doslock.rs` (real Lock/Examine
against a lazy volume through the CPU), 5 `config.rs` unit tests for
`built_in_defaults`'s exact structure, 2 CLI-flag tests, 2 real-binary
`hello_cli.rs` tests (zero-touch property, `--no-defaults` opt-out).
Manually reproduced the original bug report's exact command
end-to-end against a real built release binary and a fake `$HOME`,
confirming both the fix (`Examine: SYS` / `<DIR> C` / `<DIR> Devs` /
... / `ok`) and that `--no-defaults` reproduces the original error
verbatim. Help text, module docs, and three userdocs pages
(Volumes-and-Assigns, CLI-Reference, Configuration) updated;
Changelog flags the new default-on behavior clearly.

## New local harness: compare against amitools' own test/bin corpus, found 3 real bugs (#45-#47) — 2026-09-11

`tools/compare_amitools_suite.py`, a sibling to `compare_vamos.py`
(volamos's own ~6 hand-written fixtures) and `compare_three_way.py`
(the AmiBake/Kickstart three-way harness): runs amitools' *own* test
corpus at `~/src/amitools/test` -- ~40 small real C programs, each
pre-built with up to four real Amiga compilers, plus a pytest suite
pinning down expected output and checked-in ground-truth `.txt` files
for several -- against both volamos and `vamos`, local-only and never
bundled (amitools is GPLv2; volamos is MIT/Apache-2.0), same posture as
`compare_three_way.py`'s external AmiBake/Kickstart assets.

Each corpus entry supplies the *same* explicit `-V`/`-a` flags to both
engines rather than relying on either's own "zero-config" defaults,
which no longer agree by design since issue #43 (vamos's own test
suite assigns `sys:` to its `ram:` auto-volume with a `c`/`s`/`libs`/
`devs`/`t` skeleton; volamos's own defaults use a persistent `SYS:`
with `envarc`/`env` added and `t` under `RAM:` instead).

Initial 5-entry corpus (`dos_match`, `dos_seek`, `util_date`, `vprintf`,
`exec_rawdofmt` -- chosen for needing no companion-binary build or
extra toolchain) immediately found:

- **Issue #45** (real bug): `RawDoFmt`'s `%b` (BSTR) format reads the
  raw `u32` off the data stream and uses it directly as a byte address,
  never applying the BPTR->address shift (`addr_from_bptr`) every other
  BPTR consumer in the codebase already uses -- `execfmt.rs`.
- **Issue #46** (real bug): `dosanchor.rs`'s `strip_device_prefix`
  (added for issue #14, meant to deduplicate a doubled device prefix)
  actually strips the device prefix *entirely*, contradicting its own
  doc comment's worked example ("real hardware's `SYS:S/Shell-Startup`")
  and `MatchFirst`'s own NDK autodoc ("FULL PATH NAME" when
  `ap_Strlen != 0`) -- `ap_Buf` ends up bare-name-only, or completely
  empty for a volume-root entry.
- **Issue #47** (real bug): `Seek()` never rejects a target position
  beyond end-of-file, contradicting the NDK's own explicit "You cannot
  Seek() beyond the end of a file" -- `dosfile.rs` delegates straight
  to the host `seek()`, which (unlike real AmigaOS) allows it.
- **Issue #48** (needs real-hardware verification): `%x`/`%lx` hex
  digit case differs (volamos lowercase, vamos uppercase) -- no NDK
  autodoc pins this down either way.
- **Issue #49** (vamos's own divergence, not a volamos bug):
  `CheckDate()`'s `wday` field -- `utility.library/CheckDate`'s own NDK
  autodoc documents "the wday field ... is not checked" as a real
  historical bug; volamos matches that, vamos validates it anyway.

Also surfaced, while root-causing #48/#49: amitools' own
`test/data/*.txt` "ground truth" files are themselves generated by
capturing a `vamos` run (`test/helper/runner.py`'s `--gen-data` mode),
not independently verified against real hardware -- so for a genuinely
uncertain question, agreeing with the `.txt` file is really just
"agrees with vamos," one data point, not two. Documented directly in
the harness's own module doc as a standing caveat.

Deferred, per the plan this was scoped from: entries needing a
companion-binary build (`dos_loadseg`, `dos_runcmd`, `proc_args` with
real args) or another toolchain, the `sc`/`vc`/`agcc` flavor sweep, and
CI promotion (plausible later -- amitools itself isn't proprietary the
way AmiBake/Kickstart are -- but starts local-only for the same
prove-it-out-by-hand discipline `compare_three_way.py` used).

## Expanded the amitools corpus harness, found 5 more issues (#51-#55) — 2026-09-11

Added the "straightforward" batch identified from the full 34-test
`test/suite` inventory: `dos_examine`, `dos_findarg`, `dos_stdout`,
`util_muldiv`, `exec_copymem`, `math_double`, `math_double_trans`,
`math_fast`, `math_fast_trans` (9 new entries, 14 total). Explicitly
skipped `test_hello`/`test_raise` (call `vamostest.library`, a
`vamos`-only internal testing library with no real-AmigaOS counterpart
at all -- not a gap, just out of scope), `exec_initstruct`
(`InitStruct()`'s byte-code interpreter is a real but already-known,
already-deferred gap per `execlib.rs`'s own docs), and
`math_single`/`math_single_trans` (need `mathieeesingbas.library`/
`mathieeesingtrans.library`, entirely unimplemented -- same "real gap,
not a quick add" reasoning).

Found:

- **Issue #51** (vamos's own divergence): `IEEEDPCeil()` of a small
  negative number should yield `-0.0` (IEEE-754's sign-of-zero rule);
  volamos preserves the sign, vamos returns `+0.0`.
- **Issue #52** (needs real-hardware verification): the qNaN sign bit
  for domain-error results (`0/0`, `acos`/`asin` outside `[-1,1]`,
  `log` of a negative number) is consistently opposite between the two
  engines -- IEEE-754 doesn't mandate a specific sign here, so unlike
  every other finding this needs a real hardware check to resolve.
- **Issue #53** (likely real volamos gap, large in scope): `math_fast`/
  `math_fast_trans` (single-precision `mathffp.library`/
  `mathtrans.library`) diverge on the *majority* of their output lines,
  not just formatting -- e.g. a simple `fix1` (float-to-int of a known
  value) returns `0` in volamos where it should be `0x3e8` (1000).
  Left as a visible `FAIL`, flagged for a dedicated follow-up
  investigation (likely the FFP encode/decode itself, not a one-line
  fix) rather than triaged item-by-item here.
- **Issue #54** (vamos's own divergence): `WriteChars(msg,
  sizeof(msg))` legitimately writes a trailing `NUL` byte (`sizeof()`
  includes the string literal's implicit terminator); volamos writes
  it verbatim per `WriteChars`'s own "raw byte count, no NUL
  special-casing" NDK contract, vamos's captured output drops it.
- **Issue #55** (missing feature): `dos.library/FindArg` isn't
  implemented at all -- unhandled-library-call. NDK autodoc read and
  cited in the issue for whoever picks it up; `dosargs.rs`'s existing
  `ReadArgs` template parser looks reusable for it.

`KNOWN_DIVERGENCES` now covers `util_date`/`vprintf`/`dos_stdout`/
`math_double`/`math_double_trans` (all vamos-attributed or
genuinely-uncertain, per the harness's own established convention);
`dos_match`/`dos_seek`/`exec_rawdofmt`/`dos_findarg`/`math_fast`/
`math_fast_trans` stay visible `FAIL`s, each with a `tracking_issue`
link, since they represent real volamos-side gaps.

## Issue #53 fixed: mathffp.library/mathtrans.library FFP encoding had sign and exponent bits swapped — 2026-09-12

Root-caused via `tools/compare_amitools_suite.py`'s `math_fast`/
`math_fast_trans` entries: `mathlibs.rs`'s `ffp_to_f32`/`f32_to_ffp`
had the FFP format's sign bit and exponent field in the wrong bit
positions -- bit 0 = sign, bits 1-7 = exponent, when real FFP (verified
by hand-decoding amitools' own `test/src/math_fast.h` constants --
`FFP_ONE = $80000041`, `FFP_PI = $C90FDB42`, `FFP_1000 = $FA00004A`,
etc. -- against both bit layouts) is bit 7 = sign, bits 0-6 = exponent.
A pre-existing unit test (`ffp_one_matches_known_encoding`) had
independently re-derived the *wrong* layout from this module's own
(also wrong) doc comment instead of checking against any external
ground truth, so it passed despite encoding a real bug -- rewritten to
assert against amitools' constants directly instead, plus a new test
covering several more of them.

This single fix took `math_fast`'s substantive (non-hex-case)
divergence from vamos from ~50 of 84 lines to 3, and
`math_fast_trans`'s from ~110 of 149 lines to 20. The remaining ones
resolved two more real, narrower bugs in the same module:

- `f32_to_ffp` clamped only the *exponent field* on overflow/underflow,
  leaving whatever mantissa the original (out-of-range) value happened
  to carry -- producing a wrong-magnitude value still tagged with the
  boundary exponent. Real overflow (including `f32` itself already
  having overflowed to `+-inf`, which several `mathtrans` functions do
  routinely -- `SPExp`/`SPCosh`/`SPSinh` of a large input) saturates to
  FFP's true largest magnitude (mantissa all-`1`s, exponent `127` --
  exactly `math_fast.h`'s own `FFP_MAX`/`FFP_MAX_NEG` constants); real
  underflow (a value smaller than FFP's own floor, e.g. converting
  IEEE's `FLT_MIN`) flushes to `0` instead of clamping *up* to FFP's
  smallest nonzero magnitude. A domain-error `NaN` (`SPAcos`/`SPAsin`
  outside `[-1,1]`, `SPLog`/`SPSqrt` of a negative number) needed its
  own third case -- `0`, not the overflow saturation value, confirmed
  against `vamos`'s real output for exactly these cases.
- `SPPow` (`mathtrans.library`) computed `fnum1 ** fnum2` when real
  `SPPow` computes `fnum2 ** fnum1` -- the same historical
  argument-order quirk already known and reproduced for `SPSub`/
  `SPDiv` (their own doc comments), just not yet applied here.
  Confirmed against `math_fast_trans.c`'s own `SPPow(FFP_2, FFP_10)` ->
  `100` (`10**2`), not `1024` (`2**10`).

After all three fixes: `math_fast` is down to 2 residual lines
(`mul3`/`mul4`, an overflow-saturation boundary case sitting exactly at
FFP's maximum exponent field, where it's genuinely unclear -- without
real-hardware verification -- whether volamos's unsaturated or vamos's
saturated answer is the more correct one; left unresolved rather than
guessed at). `math_fast_trans` is down to 5 residual lines, all
1-ULP-ish mantissa differences in `acos`/`asin`/`atan` results --
consistent with ordinary cross-implementation transcendental-function
rounding variance, not a bug.

5 new/rewritten unit tests in `mathlibs.rs` (overflow saturation,
infinity saturation, NaN-vs-infinity distinction, underflow flush,
`SPPow`'s argument order via a new `mathtrans_program`/
`run_binary_ffp_via` e2e test helper alongside the existing
`mathffp_program` one). Full suite: 705 passing, clippy/fmt clean.

## Real-hardware (Copperline) verification resolves #48/#49/#51/#52 and the #53 mul3/mul4 boundary — 2026-09-12

The previous entry left several findings genuinely uncertain because
they came only from comparing volamos against `vamos` (or against
amitools' own `test/data/*.txt`, itself just a captured `vamos` run) --
agreement with `vamos` isn't a second, independent oracle. Resolved
these against real Kickstart 3.1 hardware via the Copperline emulator's
`--run`/CCP tooling: Kickstart 40.72 (from `~/src/amibake/assets/hyperion`, *not*
34.5, which is Kickstart 1.3, not 3.1), A600 model (Gayle IDE support),
a `[[filesys]]` mount of a real built Workbench 3.1.4 `Libs:` tree
(`~/amiga/wb314/full/Libs`) for disk-resident libraries like
`mathieeedoubbas.library`, `copperline-ctl`'s `run_until {loadseg}`
plus `--screenshot-after` bisection to catch scrolling CON: output at
the right moment.

Findings, each changing or confirming exactly one prior conclusion:

- **#48 (hex digit case) -- volamos was wrong, fixed.** Real hardware's
  `RawDoFmt`/`VPrintf` `%x`/`%lx` print uppercase (`FA000069`, not
  `fa000069`); `execfmt.rs`'s `FmtType::Hex` case now uses `{v:X}`.
- **#49 (CheckDate wday) -- confirmed vamos's own divergence**, no
  volamos change; matches the NDK autodoc's documented historical bug
  and now has real-hardware confirmation, not just the doc citation.
- **#51 (IEEEDPCeil sign-of-zero) -- reversed: this was actually a
  real volamos bug, not vamos's.** The original filing reasoned
  volamos's `-0.0` was "correct IEEE-754 sign-of-zero preservation" and
  vamos's `+0.0` was the divergence -- backwards. Real hardware gives
  `+0.0`, matching `vamos`. `ieeedp_ceil_handler` now forces `+0.0`
  when the mathematical result is zero. (Lesson repeated from #53's
  bit-swap bug: a plausible-sounding IEEE-754 argument is not a
  substitute for checking against an actual oracle.)
- **#52 (NaN sign bit) -- confirmed volamos's positive-signed
  convention is correct, vamos's negative-signed is vamos's own
  divergence.** Real hardware's `IEEEDPDiv(0,0)` and `IEEEDPDiv(-0,0)`
  both give the identical positive-signed `$7FF10000_00000000`.
  Separately (not something either engine's default output surfaced,
  found only via a targeted test), Rust's `f64::asin`/`acos` don't
  themselves agree on NaN sign for symmetric out-of-domain inputs
  (`(-2.0).asin()` gives a negative-signed NaN, `(2.0).asin()`/
  `(-2.0).acos()` don't) -- `ieeedp_unary` (the shared handler behind
  `acos`/`asin`/`atan`/`sin`/`cos`/`tan`/`sinh`/`cosh`/`tanh`/`exp`/
  `log`/`log10`/`sqrt`) now canonicalizes any NaN result to a fixed
  positive-signed `f64::NAN`, independent of whatever sign Rust's own
  libm happened to produce. The exact NaN payload bits beyond the sign
  weren't chased -- real hardware's `$7FF1...` vs Rust's default
  `$7FF8...` payload is treated as implementation-specific noise, same
  as the existing 1-ULP transcendental-rounding residuals.
- **#53's mul3/mul4 overflow-saturation boundary -- confirmed
  saturated.** Real hardware's `SPMul` at exactly FFP's maximum
  exponent field saturates to `FFP_MAX` (`FFFFFF7F`), matching
  `f32_to_ffp`'s already-fixed `>= 127` (not `> 127`) boundary check --
  `math_fast` is now a full three-way `PASS`, no residual lines at all.

`tools/compare_amitools_suite.py`'s `KNOWN_DIVERGENCES` entries and
corpus comments updated to match. Full workspace suite still 709
passing (21 in `mathlibs`), clippy/fmt clean, harness run after
rebuilding: only 5 non-KNOWN entries remain, all real, already-tracked
volamos gaps (`dos_match` #46, `dos_seek` #47, `exec_rawdofmt` #45,
`dos_findarg` #55 -- not implemented, and `math_fast_trans`'s 5-line
1-ULP transcendental residual under #53, left as-is since real hardware
wasn't chased for that specific sub-ULP rounding noise).

## Issue #45 fixed: RawDoFmt's %b never converted its BPTR argument to a real address — 2026-09-12

`execfmt.rs`'s `FmtType::Bstr` handling read the data-list entry
straight off as a byte address, but real `RawDoFmt`'s `%b` takes a
`BPTR` there (confirmed by amitools' own `exec_rawdofmt.c`, which
builds it via `MKBADDR(bstr)`) -- needs `addr_from_bptr` (`<< 2`)
first, the same conversion `dosbuf.rs`'s `FGetC`/`FPutC`/etc. already
apply to their own `BPTR` arguments. Also switched to the existing
`guestmem::read_bstr` helper instead of hand-rolling the length-byte
read. One-line-equivalent fix; `exec_rawdofmt` is now a full three-way
`PASS` against `vamos` and amitools' own ground truth (`BStr: 'Hoi!'`),
confirmed directly against the real binary too, not just the harness.
New regression test: `bstr_format_converts_the_bptr_to_a_real_address`.
Full suite: 710 passing, clippy/fmt clean.

## Issue #47 fixed: Seek() didn't reject a target position beyond end-of-file — 2026-09-12

`dosfile.rs`'s `DosState::seek` delegated straight to the host `std::fs::File`'s own `seek()`, which (standard POSIX behavior) happily seeks arbitrarily far past EOF. Real `Seek()`'s own NDK autodoc is explicit: "you cannot Seek() beyond the end of a file." Fixed by computing the absolute target position for all three `offset_mode`s up front (via `stream_position()` for the pre-seek position and `metadata().len()` for the file's length) and validating it against `0..=len` *before* touching the host file at all -- an out-of-range target (too far forward *or* negative) now fails with `ERROR_SEEK_ERROR` and leaves the file's actual position untouched, rather than the fallible host seek silently succeeding.

One nuance surfaced by the autodoc's own BUGS note: pre-V39 filesystems returned the *current* position (not `-1`) when this exact error occurred, a bug "fixed in the V39 filesystem." amitools' own `dos_seek` test (`test/suite/dos_seek.py`) still hardcodes that old behavior (`old_pos=14, io_err=219`) -- it's a literal assertion in vamos's own `pytest` suite, not real hardware, and vamos itself still reproduces it. volamos targets KS/WB 3.1 (V40, well past the V39 fix), so returning `-1` (`ERROR_SEEK_ERROR`'s existing `seek_handler` contract, unchanged) is the correct modern behavior, not a bug to replicate -- `tools/compare_amitools_suite.py`'s `dos_seek` entry moved from a visible tracked `FAIL` to `KNOWN_DIVERGENCES`, same treatment as #49's `CheckDate` `wday` quirk.

Three new regression tests in `dosfile.rs`: `seek_rejects_a_target_position_beyond_end_of_file`, `seek_rejects_a_negative_target_position`, `seek_to_exactly_end_of_file_still_succeeds` (confirming the boundary itself -- `position == length` -- is still allowed, only *beyond* it is rejected, per the autodoc's own "the end of the file is a Seek() positioned by zero from end" wording). Confirmed directly against the real `dos_seek_gcc` binary too: `old_pos=-1, io_err=219` for the out-of-range seek. Full suite: 713 passing, clippy/fmt clean.

## Issue #55 fixed: dos.library/FindArg implemented — 2026-09-12

`FindArg(template, keyword)` was listed in the LVO table but had no registered handler at all -- an unhandled-library-call trap. Implemented on top of `dosargs.rs`'s existing `ReadArgs` template parser (`parse_template`/`matches_keyword`), which already recognized everything `FindArg` needs: a `NAME=ABBREV` template slot's two names, matched case-insensitively. New pure `find_arg(template, keyword) -> i32` function (mirroring the existing `read_args`/`free_args` split from their own `*_handler` wrappers) returns the zero-based slot index or `-1`; a malformed template has no separate error-reporting channel per `FindArg`'s own NDK autodoc (only an index or `-1` is documented), so it's treated the same as "not found" rather than propagating `ERROR_BAD_TEMPLATE`.

Confirmed directly against the real `dos_findarg_gcc` binary: all four cases (`a=b/k` matched by either name, an unmatched keyword, and a `/M` slot's index) now match amitools' own expected output exactly. Five new unit tests. `dos_findarg` is now a full three-way `PASS` in the harness -- the one remaining gap it exists to catch is closed.

## Issue #46 investigated, not fixed: conflicting real-hardware evidence, needs a genuine FFS-backed re-test

Attempted this issue's proposed fix (stop `strip_device_prefix`-ing `ap_Buf`, matching `vamos`'s and the NDK autodoc's "FULL PATH NAME" wording) and verified it against real Kickstart 3.1 hardware (Copperline, A600, 40.72 ROM) before committing to it, since it would directly revert issue #14's own real-hardware-confirmed fix. The two came back genuinely conflicting:

- Running amitools' own `dos_match_gcc` under Copperline's `--run` convenience boot (auto-mounts the executable's directory as `RunProg:`) showed `ap_Buf` clearly retaining the full device-qualified path (`c RunProg:c 64 65`, etc.) -- matching this issue's diagnosis and `vamos`'s output.
- Re-running #14's own exact repro (`Delete SYS:S/Shell-Startup`, real `wb314` `C:Delete` binary) under the same Copperline setup (`RunProg:victim.txt`) showed a **single**, non-doubled `Deleted` line -- even though `ap_Buf` for that match would, per the above, already carry the full prefix.
- Applying the proposed fix and re-running volamos's *own* `Delete SYS:S/Shell-Startup` against the exact scratch setup that originally confirmed #14 immediately **reintroduced #14's exact doubled-prefix bug** (`SYS:SYS:S/Shell-Startup  Deleted`) -- a direct, reproducible, in-repo regression, not a matter of interpretation.

Since Copperline's `--run`-provided `RunProg:`/`RunBoot:` volumes are documented as "virtual filesystem volumes using the host filesystem interface" -- plausibly Copperline's own simplified host-directory bridge, not necessarily identical to genuine AmigaDOS/FastFileSystem packet-level behavior -- the direct in-repo regression evidence was trusted over the `--run`-based hardware test, and the change was reverted rather than shipped on inconclusive grounds. #14's original verification used a real `[[filesys]]`-mounted disk volume through a full AmiBake OS 3.1.4 corpus (genuine FFS); resolving #46 properly needs `dos_match_gcc` re-tested the same way, not through `--run`'s convenience mount. Documented on the issue; left open, not closed.

## Issue #46 resolved: ap_Buf tracks the caller's own pattern qualification, not internal VFS-canonical form — 2026-09-12

Followed up on the previous entry's inconclusive investigation, using the technique the user pointed at directly: Copperline's `[ide]`/`[scsi]`/`[lide]` directory-mount (`master = { path = "...", filesystem = "ffs" }`), which synthesizes a *genuine* in-memory FFS/OFS volume with a real Rigid Disk Block at boot -- discarded on exit -- rather than `--run`'s convenience `RunProg:`/`RunBoot:` bridge or `[[filesys]]`'s own `HOSTFS<n>:` handler, neither of which necessarily exercises real `dos.library`/filesystem packet-level behavior.

Three genuine-FFS-backed real-hardware tests (Kickstart 40.72, A600) settled it definitively:

1. `dos_match_gcc sys:` (device-qualified pattern): `ap_Buf` entries are device-qualified (`sys:c`, `sys:devs`, ...) -- confirms #46's original claim, this time via a trustworthy method.
2. `Delete SYS:S/Shell-Startup` (device-qualified pattern): prints a single, non-doubled `SYS:S/Shell-Startup  Deleted` -- confirms #14's original repro still holds even with a fully-qualified `ap_Buf`.
3. `dos_match_gcc Shell-Startup` after `cd S` (**no** device or path prefix in the pattern at all): `ap_Buf` comes back completely unqualified, identical to `fib_FileName` (`Shell-Startup Shell-Startup ...`) -- even though the scan's own internal resolution is fully qualified (`SYS:S/`) to actually find the file.

Test 3 is the key that reconciles 1 and 2: **`ap_Buf`'s qualification level tracks whatever the caller's own pattern text specified, not this module's internal `VFS`-canonical form.** Real `Delete`'s own multi-step algorithm apparently issues a *second*, purely relative `MatchFirst` (after its own internal `CurrentDir()`) to build its display string -- on real hardware that second call's `ap_Buf` comes back unqualified (matching its own relative pattern), so concatenating it with a separately-scanned device prefix never doubles. volamos's previous implementation always fully-qualified `ap_Buf` regardless of the query's own qualification (`dir_part` for a bare pattern was always built from `Vfs::cwd()`), so its own equivalent internal second `MatchFirst` call was *also* over-qualified, and doubled when `strip_device_prefix` was removed -- explaining the earlier regression precisely.

Fixed properly this time: `ScanLevel` gained a `display_prefix` field, threaded independently of the existing (still fully-`VFS`-qualified, used for real host resolution) `dir_amiga_path` through every `APF_DODIR` descent level. `match_first` computes it alongside `dir_part`/`name_part`: the caller's own literal prefix text when the pattern had one, empty string when it didn't (instead of always falling back to `cwd()`). The non-wildcard branch's `ap_Buf` is now simply the caller's own literal pattern text verbatim (`pat_str`), not `entry.amiga_path`. `write_match_result` no longer strips anything -- `strip_device_prefix` is gone entirely, replaced by `display_path` already being correct at every call site.

Verified: `Delete SYS:S/Shell-Startup` still single-prefixed after this fix (the actual regression test that mattered), `dos_match`'s `ap_Buf` column now matches `vamos`'s exactly on every row. Two new unit tests (`ap_buf_has_no_device_qualifier_for_a_bare_cwd_relative_pattern`, `ap_buf_for_a_wildcard_scan_keeps_the_callers_own_device_prefix`) plus a rewritten one. `dos_match`'s only remaining mismatch is narrower and separately filed (#58): the volume-root rows' `fib_FileName` (confirmed via the same real-hardware tests to want blank, not `"SYS"`/`"sys:"`) and an `APF_DirChanged` flag question `own_display_name` -- a function shared with plain `Lock()`/`Examine()`, not just `AnchorPath` -- would need its own separate real-hardware check before changing. Full suite: 720 passing, clippy/fmt clean.

## Issue #58 (finding 1 of 2) fixed: AnchorPath's own fib_FileName is blank for a bare volume root — 2026-09-12

Verified via a dedicated real-hardware check (Copperline, genuine in-memory FFS via `[ide]`): a plain `Lock("SYS:")`/`Examine()` on a bare volume root reports `fib_FileName` as `"SYS"` (the volume name) -- confirming `doslock.rs`'s shared `own_display_name` is *already correct* for that call site and must not be touched. But `MatchFirst("sys:", ...)`'s own two volume-root reports both have a **blank** `fib_FileName` on the same real hardware -- a distinct convention specific to `AnchorPath`'s own reporting (matching the NDK autodoc's note that "patterns with trailing slashes may cause MatchFirst()/MatchNext() to return ... a filename of the empty string").

Fixed by adding a new `dosanchor.rs`-local `anchor_display_name` (same last-path-component logic as `own_display_name`, but returning `""` instead of falling back to the volume name when there's no non-empty component), used at `dosanchor.rs`'s own two `own_display_name` call sites instead of the shared `doslock.rs` function, which is now used only by its own `Examine()` path. New test: `fib_filename_is_blank_for_a_bare_volume_root_match`.

While re-verifying "finding 2" (the `APF_DirChanged` flag question) against this same real-hardware run, found it's not quite what the original filing assumed: the `"c"` entry's own `ap_Flags` (`65` = `APF_DIR_CHANGED | APF_DOWILD`) **already matches real hardware exactly** -- `vamos`'s `1` (no `DIR_CHANGED` bit) is the one that diverges from real hardware there, not volamos. The genuinely open question is narrower and structural: real hardware's volume-root scan reported the root entry **twice, both at the very end** (after all five children, back-to-back, flags `73` then `9`), not framing the children with one leading + one trailing report the way both `vamos` and volamos's current `AnchorMatchState`/`ScanLevel` state machine assume. That's a deeper change to the scan's own event sequence, not a flag-value tweak -- left open on #58 with this refined understanding rather than attempted this session. Full suite: 721 passing, clippy/fmt clean.

## mathieeesingbas.library/mathieeesingtrans.library implemented — 2026-09-12

Simon: "it sounds like it would be worth adding support for mathieeesingbas.library and mathieeesingtrans.library" -- these two were previously only fake-succeeding `OpenLibrary` stand-ins (`STANDARD_WORKBENCH_LIBRARIES`, no real LVOs), matching the amitools harness's own "real gap, not a quick add" deferral note for `math_single`/`math_single_trans`.

**LVO tables**: extracted from AROS's own `workbench/libs/{mathieeesingbas,mathieeesingtrans}/*.conf` via `tools/gen_lvos.py`, same commit (`c207aae1d67ac419553530b80eb62dcab2f923ee`) already used for the double-precision tables, `--start-bias 24`. Every offset is a mechanical `IEEEDP*` -> `IEEESP*` rename at the *same* LVO number (`IEEESPFix`/`IEEEDPFix` both `-30`, and so on down both lists) -- independently cross-checked against <https://anadoxin.org/blog/amigaos-stdlib-vector-tables.html/>, which lists the same values.

**`crates/volamos-core/src/mathlibs.rs`**: `ieeesp_*` handlers operate on plain `f32` (`from_bits`/`to_bits`, one register per value) mirroring `ieeedp_*`'s `f64`/register-pair shape function-for-function -- `Fix`/`Flt`/`Cmp`/`Tst`/`Abs`/`Neg`/`Add`/`Sub`/`Mul`/`Div`/`Floor`/`Ceil` (mathieeesingbas) and `Atan`/`Sin`/`Cos`/`Tan`/`Sincos`/`Sinh`/`Cosh`/`Tanh`/`Exp`/`Log`/`Pow`/`Sqrt`/`Tieee`/`Fieee`/`Asin`/`Acos`/`Log10` (mathieeesingtrans). `IEEESPCeil`/`ieeesp_unary`'s NaN canonicalization carry over the double-precision real-hardware findings (issues #51/#52) *by analogy*, not independently re-verified for singles. `IEEESPTieee`/`IEEESPFieee` are real documented no-ops (their own NDK autodoc: "included for completeness... just return the input parameter", since this library's native format already is IEEE single) -- `mathieeedoubtrans.library`'s equivalents do a real double<->single conversion, so this isn't just a copy-paste of that pair.

**Real bug found via `amitools`' own `math_single_trans` ground truth** (not from a saved/assumed value): `IEEESPPow`'s AROS `.conf` register order (`D1`, `D0` for the C prototype's `x`, `y`) is *not* the naive `D0`-then-`D1` every other single-precision two-argument call in these libraries uses -- already documented in the code before running the real binary. But the FIRST implementation attempt additionally got the base/exponent relationship backwards: `IEEESPPow(3.0, 4.0)` must give `64.0` (`4**3`), not `81.0` (`3**4`) -- confirmed directly against `test/data/math_single_trans.txt`. Tracing this down also turned up that `mathieeedoubtrans.library`'s existing, already-shipped `IEEEDPPow` has the *same* base/exponent relationship (`D0`/`D1` register pair is the real base, `D2`/`D3` the real exponent) -- it was already correct (matches `math_double_trans.txt`'s own `pow5: 3**4 -> 64` line, previously unnoticed since nothing had cross-checked the *labels*, only the pass/fail), just mislabeled in its own doc comment as `x.powf(y)` in the naive sense. Both doc comments corrected; `sp_pow_handler`'s FFP `SPPow` (mathtrans.library) has the same base/exponent shape too -- three-for-three across the FFP/single/double math libraries now.

**Address space**: `MATHIEEESINGBAS_LIBRARY_BASE`/`MATHIEEESINGTRANS_LIBRARY_BASE` (`0x27B0`/`0x29B0`, following the existing chunked-`0x200`-per-library convention) landed *past* `TRAP_TABLE_END` (`0x2600` at the time), which is where guest code/data starts loading -- an oversight caught by a full test-suite run, not by inspection: `dispatch::tests::small_stack_overflow_from_deep_pushes_is_detected` and `dosdatestr::tests::end_to_end_str_to_date_parses_date_and_time` both failed with unrelated-looking errors (`EmptyContinuationStack`, a date-parsing assertion) because `write_library_node` for the two new bases was overwriting bytes of those tests' own loaded guest programs. Fixed by growing `backend::TRAP_TABLE_SIZE` from `0x2600` to `0x2A00` (the same "grow it by one more chunk" pattern already used seven times for every previous real library base, one more doc-comment entry added to the existing list) -- exactly the intended fix mechanism, just not applied preemptively. Lesson: when adding a new real library base, always confirm the new address is still below the *current* `TRAP_TABLE_END`, not just "next after the previous highest constant" -- and always run the full workspace suite (not just the new code's own tests) before considering a new-library addition done, since a collision here manifests as an unrelated-looking failure in a totally different module's test.

Six new unit tests in `mathlibs.rs` (arithmetic natural order, fix/flt round trip, ceil sign, the corrected `Pow` base/exponent order, `Tieee`/`Fieee` identity, NaN canonicalization). Confirmed directly against the real `math_single_gcc`/`math_single_trans_gcc` binaries: only the already-understood `vamos`-side NaN-sign divergence (issue #52) and, for trans, the same 1-ULP transcendental rounding noise `math_fast_trans` already has (issue #53's residual) remain -- both added to `tools/compare_amitools_suite.py`'s `KNOWN_DIVERGENCES`/`CORPUS`, replacing its old "deferred, real gap" note. Full suite: 729 passing, clippy/fmt clean.

## `exec.library`'s `SetFunction` implemented — 2026-10-10

Simon asked whether `SetFunction` could be implemented or tested at all, having noticed the 2026-08-19 gap audit (above) deliberately excluded it alongside `MakeLibrary` on the assumption it would need "a jump-table slot that means call back into guest code" -- a primitive this runtime didn't have. Working through the real semantics showed that assumption doesn't actually hold for `SetFunction`: installing a hook is the *opposite* direction from a callback -- the entry needs to stop being a host trap and become a real, directly-executable `JMP` to guest code, which the `m68k` backend already runs as an ordinary instruction with zero host involvement once installed. `crate::execlib::make_library`'s `MakeLibrary` already proves the same "fake jump table, real `JMP abs.l` entries" trick works, for a genuinely `LoadSeg`ed library's own vectors -- `SetFunction` just needed the same trick applied to a single already-registered LVO instead of a whole fresh library.

The remaining design question (posed by Simon, refined together): what should the "old function pointer" `SetFunction` hands back actually *be*, given volamos's "original" behavior for a never-before-patched LVO is a host-native handler, not real guest code? Simon's first idea was a bare recognizable magic number, checked for on a later restore call -- workable for patch/restore, but breaks the far more common real-world idiom of a hook *chaining through* the old pointer to get default behavior (log an allocation, then call the real `AllocMem`). Settled instead on making the returned value a real, directly-callable stub: a verbatim copy of the entry's previous raw 6 bytes (the 2-byte trap opcode most LVOs have, or a previous `JMP`'s target if already patched once), written into a new small scratch pool (`crate::execsetfunc::STUB_POOL_BASE`, a 10th chunk grown onto `backend::TRAP_TABLE_SIZE`, same "grow by one more `0x200` chunk" pattern used for every previous real library base). Calling the stub traps exactly like the un-patched entry would have (the slot number embedded in its copied opcode's low 12 bits is independent of which address it's read from), so chain-through works for free -- and no restore-detection bookkeeping is needed at all: a stub is only ever synthesized the *first* time an LVO is patched (every later call, patch or restore alike, finds a real `JMP` already there and just reads its target back out), so the entry's own memory content always says what to do next.

New module `crates/volamos-core/src/execsetfunc.rs`, registered into `Runtime::new` alongside the other `exec.library` registrations. One new end-to-end unit test in `dispatch.rs` (`set_function_patches_chains_through_and_restores`): a from-scratch fake "library" vector that returns a marker value, patched to a hand-assembled guest hook that chains through (via the saved old pointer) and adds to the result, then restored -- asserting all three stages (baseline, chained-hook, restored) land on their exact expected values in one pass. Known limitation, documented rather than fixed: an auto-created fake (vamos-escape-hatch) library's whole jump-table block is one repeated trap opcode with no real inter-entry padding, so a 6-byte `JMP abs.l` write there would clobber the next entry two bytes over -- patching a *registered* library's LVO (every `dos.library`/`exec.library`/etc. entry this runtime implements) is unaffected, since those already follow the real 6-byte-per-vector convention with genuine padding between entries. `userdocs/Supported-Libraries.md` and `userdocs/Changelog.md` updated to drop `SetFunction` from the "deliberately out of scope" list (the `MakeLibrary` half of that note still stands -- it exists as a host-side primitive but isn't wired up as a guest-callable LVO). Both docs and the module's own doc comment now also flag the real limitation Simon raised after the initial implementation: a patch lives purely in one `Runtime`'s in-memory jump table, with no persistence across separate `volamos` invocations and no shared system-wide library state -- real `SetFunction`'s classic uses (`Enforcer`, `SnoopDos`, a resident debugger) matter because one running `exec.library` instance is shared by every process on a real machine, which `volamos`'s one-guest-process-per-invocation model has no equivalent of. So this is only useful for testing a program's own hooking logic against itself (chain-through, restore, re-entrant calls within the same run), not for emulating a real system-wide patch tool. Full suite: 881 passing, clippy/fmt clean.
