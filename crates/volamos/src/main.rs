//! `volamos` command-line entry point.
//!
//! Loads an AmigaOS "hunk" CLI executable, runs it against
//! `volamos-core`'s fake-library dispatch runtime, and exits with the
//! guest program's own exit code.
//!
//! ```text
//! volamos [-v|--verbose] [-s|--snoop] [-V NAME:hostdir]... [-a NAME:target[+target...]]...
//!         [--cwd AMIGAPATH] [--auto-assign HOSTDIR] <program> [args...]
//! ```
//!
//! `[args...]` is passed through to the guest program per AmigaOS
//! startup convention (joined with spaces into a command-line buffer,
//! `A0`/`D0` -- see `volamos_core::dispatch::Runtime::new`); a program
//! that parses its own arguments (e.g. via `ReadArgs`) can read them
//! from there. `-v`/`--verbose` logs each trapped library call (library
//! name, LVO, and handler name) to stderr as it happens; `-s`/`--snoop`
//! is a `SnoopDos`-style lighter-weight alternative that logs only
//! resource-opening calls (`OpenLibrary`/`OldOpenLibrary`, `Open`) --
//! what was requested and whether it resolved to a real/unimplemented
//! library or succeeded/failed for a file (see
//! [`volamos_core::dispatch::CallInfo::detail`]). Both can be given
//! together, in which case `--verbose` wins (its per-call output
//! already includes the same detail inline).
//!
//! `-V`/`--volume`, `-a`/`--assign`, `--cwd`, and `--auto-assign` set up
//! a [`volamos_core::vfs::Vfs`] for `dos.library`'s path-based calls
//! (`Open`, `Lock`, `Examine`, ...) -- see [`Cli`] for the exact
//! grammar and the `--cwd` defaulting rule (the host's current
//! directory, issue #518). Since issue #43, a built-in
//! standard-volume defaults layer (`SYS:`/`RAM:` and the standard
//! `C:`/`S:`/`LIBS:`/`DEVS:`/`ENVARC:`/`T:`/`ENV:` assigns onto them,
//! all backed by host directories created lazily on first actual use)
//! is active by default, so these names resolve out of the box even
//! with none of those flags given -- `--no-defaults`/`DEFAULTS=false`
//! restores the original pre-#43 behavior of installing no `Vfs` at all
//! in that case, so path-based dos.library calls fail cleanly with an
//! IoErr (`Input`/`Output`/`PutStr`/... still work either way) -- see
//! [`config::built_in_defaults`] for the full design.
//!
//! `--stack SIZE` (Phase 3 stage 6) overrides the guest stack region's
//! size (default [`volamos_core::DEFAULT_STACK_SIZE`], 64 KiB); `SIZE`
//! is a plain byte count, optionally suffixed `K`/`k` (KiB) or `M`/`m`
//! (MiB) -- see [`parse_byte_size`]. Values below
//! [`volamos_core::MIN_STACK_SIZE`] are silently clamped up to it by
//! [`volamos_core::dispatch::Runtime::new`], mirroring real AmigaOS's
//! own stack-size clamp.
//!
//! The guest memory map (issue #332) follows the `--cpu` by default:
//! 2 MiB chip + 8 MiB Zorro II fast + 1.5 MiB slow for a 24-bit
//! 68000/68010, 2 MiB chip + 8 MiB fast + 64 MiB CPU-board RAM for a
//! 32-bit CPU. `--chip`/`--fast`/`--slow`/`--accel`/`--z3` resize
//! individual classes (0 removes one); [`resolve_memory_layout`] turns
//! them into a [`volamos_core::memmap::MemoryLayout`].
//!
//! `--ram SIZE` is the older single-range spelling: total RAM as chip
//! plus one block of fast RAM, same `K`/`M`-suffixed syntax as
//! `--stack`, and cannot be mixed with the region flags. The stack
//! lives at the top of the gap-free run of RAM from address 0 (the
//! "primary segment": all of `--ram`'s range, or chip plus an abutting
//! `--fast`). `--stack` must leave real room within it for the loaded
//! program and the runtime's own guest heap -- [`run`]/
//! [`run_nested_program`] check this upfront and fail with a clear
//! error (rather than letting [`volamos_core::dispatch::Runtime::new`]
//! panic deep inside guest-heap setup) if `--stack` is too close to or
//! exceeds `--ram`. `--ram` must also be an address space the `--cpu`
//! model can actually reach: a 68000/68010 has a 24-bit address bus, so
//! anything above 16 MiB puts the guest stack at an address the CPU
//! cannot express, and [`check_ram_addressable`] refuses that
//! combination up front too.
//!
//! `--cpu MODEL` picks the emulated [`CpuType`] (default `68000`, the
//! lowest common denominator every Kickstart 3.1 machine shares -- see
//! [`volamos_core::backend::M68kCpu`]'s doc comment); `--fpu`/`--no-fpu`
//! sets whether a coprocessor FPU is fitted (default: no FPU, except
//! the full `--cpu 68040`/`68060`, whose on-die FPU defaults present --
//! see [`resolve_cpu_and_fpu`]), only meaningful for `--cpu 68020` and
//! later -- see
//! [`volamos_core::backend::M68kCpu::with_config`]. A nested `System()`/
//! `Execute()` run (see [`run_nested_program`]) reuses the same CPU
//! configuration as the top-level run, same as `--stack`.
//!
//! `~/.volamos`, a `.volamos` next to the launched binary, and a
//! `.volamos` in the current directory supply default values for all
//! of the above (except `<program>`/`[args...]` themselves) so a
//! repeated-use project or self-contained toolchain doesn't need to
//! retype them -- explicit flags on the command line always win, then
//! the cwd file, then the program-directory file, then the global one
//! -- see [`config`]'s module doc for the exact grammar and merge
//! semantics. `--config FILE` reads that file instead, and
//! `--no-config` reads none (issue #457). `--completions SHELL` and
//! `--man-page` print shell integration generated from the same clap
//! definition and exit without a `<program>` (see [`completions`]).

mod completions;
mod config;
mod gdbserver;
mod geiger_prof;
mod profile_out;
mod report;

use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{ArgAction, Parser, ValueHint};

use volamos_core::backend::{CpuType, M68kCpu, TRAP_TABLE_END, address_mask, addressable_bytes};
use volamos_core::dispatch::{Runtime, StartConfig, TraceEvent};
use volamos_core::exectask::install_host_break_handler;
use volamos_core::loader::Location;
use volamos_core::memmap::RegionKind;
use volamos_core::memory::{DcacheGeometry, FlatMemory, MemWaitCosts, MemWaitModel, RegionCost};
use volamos_core::vfs::{Vfs, VfsConfig};
use volamos_core::{DEFAULT_STACK_SIZE, LoadError, loader};

/// Minimum bytes of address space [`run`]/[`run_nested_program`]
/// require to remain between the loaded program's end and the top of
/// the guest stack region, beyond `--stack` itself -- real room for
/// [`Runtime::new`]'s own guest heap setup (the fake current task's
/// `struct Process`, its `pr_CLI`, the command-line buffer, ...) plus
/// headroom for the guest program's own `AllocMem`/etc. calls. Not
/// tied precisely to those internal structures' exact sizes (a few
/// hundred bytes today) -- a generous, stable margin that doesn't need
/// to change every time something inside `Runtime::new` grows by a few
/// bytes.
const MIN_HEAP_HEADROOM: u32 = 4096;

/// The CLI-only instrumentation family, kept together -- see
/// [`Options::sanitize`]'s doc for why instrumentation flags
/// deliberately aren't part of `config::Overrides` (a stale config file
/// silently enabling a debugging mode is a surprise nobody wants).
///
/// Grouped into a struct rather than threaded as more positional
/// arguments: `parse_args_raw`/`resolve` already carry a four-element
/// tuple, and growing it to a handful of interchangeable `bool`s is
/// exactly how arguments end up swapped at a call site.
///
/// Note `dirty_heap` living here is a *packaging* decision, not a
/// behavioural one: it is deliberately independent of `enabled` and
/// works with no shadow map installed at all (see its own doc). These
/// flags share a home because they share a lifecycle -- all CLI-only,
/// all applied to a freshly-built `Runtime` -- not because one implies
/// another.
#[derive(Debug, Default, Clone)]
struct InstrumentationOptions {
    /// `--sanitize`: install the shadow map and check every guest access.
    enabled: bool,
    /// `--sanitize-uninit`: additionally report reads of memory that was
    /// allocated but never written. Off by default even with
    /// `--sanitize`, because uninitialized-read detection is the
    /// noisiest class in any sanitizer -- see `crate::sanitize`'s docs
    /// and issue #68.
    uninit: bool,
    /// `--sanitize-lowmem` (issue #71): report guest data accesses into
    /// the exception vector table -- NULL-pointer dereferences.
    lowmem: bool,
    /// `--sanitize-wild` (issue #72): report guest data accesses to
    /// addresses no memory backs -- wild pointers, and reads or writes
    /// of hardware registers volamos doesn't have.
    wild: bool,
    /// `--sanitize-ignore-pc`: guest PCs whose violations are
    /// suppressed, for silencing a site that has already been triaged
    /// without needing a suppression file.
    ignore_pcs: Vec<u32>,
    /// `--dirty-heap` (issue #80): fill every non-`MEMF_CLEAR`
    /// allocation with a poison pattern instead of leaving it as the
    /// zeros volamos's memory happens to start as, so a guest relying
    /// on uncleared memory being zero fails here the way it can on real
    /// hardware.
    ///
    /// Independent of [`Self::enabled`] in both directions: this one
    /// *changes what the guest sees* rather than observing it, which is
    /// why it is not folded into `--sanitize` (whose
    /// never-perturb-the-program property is worth protecting), and it
    /// is useful on its own with no shadow map and no slowdown.
    dirty_heap: bool,
    /// `--uae-debug` (issue #140): UAE's debug sprintf port at
    /// `0xBFFF00`; formatted guest text goes to stderr. Lives here for
    /// the same reasons as the flags above -- CLI-only (a stale config
    /// file must not start diverting stores), applied to a freshly built
    /// `FlatMemory`/`Runtime`, and inherited by nested runs -- though it
    /// observes nothing: see [`Self::forces_interpreter`].
    uae_debug: bool,
    /// `--emu68-debug` (issue #140): Emu68's debug byte port at
    /// `0xDEADBEEF`; same CLI-only/JIT/nesting treatment as
    /// [`Self::uae_debug`], and independent of it (both may be on).
    emu68_debug: bool,
}

impl InstrumentationOptions {
    /// Whether the trace JIT must stay off: both the shadow map and the
    /// debug ports hook guest stores, which the JIT's raw-pointer memory
    /// path bypasses. Like `--sanitize` before it, this silently wins
    /// over `--jit` (the interpreter is an exact substitute).
    fn forces_interpreter(&self) -> bool {
        self.enabled || self.uae_debug || self.emu68_debug
    }

    /// Installs the `--uae-debug`/`--emu68-debug` ports on `mem` (a
    /// no-op for whichever is off).
    fn install_debug_ports(&self, mem: &mut FlatMemory, cpu_type: CpuType) {
        if self.uae_debug {
            volamos_core::uaedebug::install(
                mem,
                cpu_type,
                Box::new(volamos_core::uaedebug::StderrSink),
            );
            // The uaelib trap is an A-line opcode the guest jumps to at
            // $F0FF60: ROM space on a UAE machine, so not RAM in a real
            // memory map. Give it its two bytes of backing unless RAM
            // already covers them (a large --ram).
            if !volamos_core::AddressSpace::is_mapped(
                &*mem,
                volamos_core::uaelibdebug::UAELIB_ADDRESS,
                volamos_core::uaelibdebug::UAELIB_STUB_SIZE,
            ) {
                mem.map_segment(
                    volamos_core::uaelibdebug::UAELIB_ADDRESS,
                    volamos_core::uaelibdebug::UAELIB_STUB_SIZE,
                );
            }
        }
        if self.emu68_debug {
            volamos_core::emu68debug::install(mem, Box::new(volamos_core::uaedebug::StderrSink));
        }
    }

    /// Keeps the enabled debug ports out of the guest heap; see
    /// [`Runtime::reserve_uae_debug_port`] and
    /// [`Runtime::reserve_emu68_debug_port`].
    fn reserve_debug_ports(&self, runtime: &mut Runtime<M68kCpu>) -> Result<(), String> {
        if self.uae_debug {
            runtime
                .reserve_uae_debug_port()
                .map_err(|e| format!("--uae-debug: {e}"))?;
            // Ok(false) (RAM doesn't reach the trap) is warned about once
            // at startup by `run`, not here, so nested runs stay quiet.
            runtime
                .enable_uaelib_debug(Box::new(volamos_core::uaedebug::StderrSink))
                .map_err(|e| format!("--uae-debug: {e}"))?;
        }
        if self.emu68_debug {
            runtime
                .reserve_emu68_debug_port()
                .map_err(|e| format!("--emu68-debug: {e}"))?;
        }
        Ok(())
    }

    /// Applies these options to a freshly-installed shadow map. A no-op
    /// when sanitizing is off (there is no shadow map to configure).
    fn apply(&self, mem: &mut FlatMemory) {
        let Some(shadow) = mem.shadow_mut() else {
            return;
        };
        shadow.report_uninit = self.uninit;
        shadow.report_low_memory = self.lowmem;
        shadow.report_wild = self.wild;
        for &pc in &self.ignore_pcs {
            shadow.ignore_pc(pc);
        }
    }
}

/// Where an `opts.jit == true` actually came from -- an explicit
/// `--jit`/`--no-jit` on this command line, or a `JIT=true`/`JIT=false`
/// line in a `~/.volamos`/`.volamos` config file (see
/// [`crate::config`]'s module doc for the full precedence chain). Exists
/// solely so [`check_clock_mhz_jit`]'s error message can name the flag
/// the user actually needs to change, rather than always saying "drop
/// --jit" to someone who never typed it -- a `JIT=true` sitting in a
/// config file they may not even remember exists is a much easier
/// mistake to make than a stray `--jit` on the command line right in
/// front of the `--clock-mhz` that conflicts with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JitSource {
    /// `jit` is `false` (the default, or an explicit `--no-jit`/
    /// `JIT=false`) -- never actually consulted by
    /// [`check_clock_mhz_jit`], since there's nothing to complain about,
    /// but kept as the [`Options::jit_source`] default so every
    /// `Options` value has one.
    Default,
    /// `jit` is `true` because of `--jit` on this command line.
    CommandLine,
    /// `jit` is `true` because of `JIT=true` in a config file, with no
    /// overriding `--jit`/`--no-jit` on the command line itself.
    ConfigFile,
}

/// What `--net` gives the guest -- see [`Options::net`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum Net {
    /// No `--net`: no `bsdsocket.library`, as on a system without a
    /// TCP/IP stack.
    #[default]
    #[value(skip)]
    Off,
    /// `--net`, `--net=host`: the host's network, through the host's
    /// sockets.
    Host,
    /// `--net=loopback`: only the host's loopback interface -- see
    /// [`volamos_core::bsdsocket::NetAccess::Loopback`].
    Loopback,
}

impl Net {
    /// What the guest's sockets reach, or `None` for no
    /// `bsdsocket.library` at all.
    fn access(self) -> Option<volamos_core::bsdsocket::NetAccess> {
        use volamos_core::bsdsocket::NetAccess;
        match self {
            Self::Off => None,
            Self::Host => Some(NetAccess::Host),
            Self::Loopback => Some(NetAccess::Loopback),
        }
    }
}

/// What `--fpsp` emulates of the 68040/68060 software package -- see
/// [`Options::fpsp`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum Fpsp {
    /// No `--fpsp`: whatever the package would do traps, as on a bare CPU.
    #[default]
    #[value(skip)]
    Off,
    /// `--fpsp=data`: only the work that depends on the operands --
    /// see [`volamos_core::backend::M68kCpu::set_emulate_data_traps`].
    Data,
    /// `--fpsp`, `--fpsp=full`: all of it.
    Full,
}

impl Fpsp {
    /// Sets `cpu`'s emulation flags for this mode. The 040 ones need a
    /// call whatever the mode -- see
    /// [`volamos_core::backend::M68kCpu::set_emulate_unimplemented_040`].
    fn apply(self, cpu: &mut M68kCpu) {
        cpu.set_emulate_unimplemented_060(self == Self::Full);
        cpu.set_emulate_unimplemented_040(self == Self::Full);
        cpu.set_emulate_data_traps(self == Self::Data);
    }
}

#[derive(Debug)]
struct Options {
    verbose: bool,
    snoop: bool,
    program: String,
    /// The program's arguments, lossily as text: what the parsing tests
    /// check. The run itself uses [`Self::guest_args_os`].
    #[cfg_attr(not(test), allow(dead_code))]
    guest_args: Vec<String>,
    /// `--workbench`: start the program as Workbench does, with
    /// `guest_args` as project files. CLI-only: not a config key, since
    /// it changes what `guest_args` mean.
    workbench: bool,
    /// `--shell`: run <program> as an AmigaDOS Shell (`L:Shell-Seg`).
    /// CLI-only, like `--workbench`.
    shell: bool,
    /// `--gdbserver`: where to listen for gdb. CLI-only: see
    /// [`gdbserver`].
    gdbserver: Option<std::net::SocketAddr>,
    /// `--gdbserver-nowait`: start the program without waiting for gdb.
    gdbserver_nowait: bool,
    /// `--report-json FILE` (issue #458): see [`report`].
    report_json: Option<PathBuf>,
    /// `--audio-wav FILE` (issue #629): the top-level program's audio goes
    /// to this WAV file, through the built-in `volamos.audio` AHI driver.
    audio_wav: Option<PathBuf>,
    /// `--audio-stems DIR` (issue #629): `master.wav` and a file per source in
    /// this directory ([`volamos_core::audio::StemSink`]).
    audio_stems: Option<PathBuf>,
    /// `--audio` (issue #629): the audio is played through the host's audio
    /// device. Needs the `host-audio` build feature.
    audio_live: bool,
    /// The generated files `--audio`/`--audio-wav` make appear
    /// ([`volamos_core::audio::mode_file`]), in a directory that is in
    /// `ephemeral_dirs`.
    virtual_files: volamos_core::vfs::VirtualFiles,
    /// `--profile FILE` (issue #456): see [`profile_out`].
    profile: Option<PathBuf>,
    /// `--coverage FILE` (issue #456): see [`profile_out`].
    coverage: Option<PathBuf>,
    /// `--geiger-profile FILE` and `--geiger-rate`: see [`geiger_prof`].
    geiger_profile: Option<PathBuf>,
    geiger_rate: u32,
    volumes: Vec<(String, PathBuf)>,
    /// `-D`/`--disk`/`DISK`: disk images for `scsi.device` (issue #461).
    disks: Vec<volamos_core::diskimage::DiskImageSpec>,
    assigns: Vec<(String, Vec<String>)>,
    /// `--var`/`VAR`: local variables the initial process starts with,
    /// applied in order so a later entry for the same name wins (see
    /// `config::merge` for the cross-source order).
    vars: Vec<(String, String)>,
    /// `--read-only`/`READ_ONLY`: volume and assign names the guest may
    /// not change (issue #455); see `volamos_core::vfs`'s module docs.
    read_only: Vec<String>,
    /// `--no-sidecars`/`NO_SIDECARS`: volume and assign names (or `*`) that
    /// keep no `.uaem` metadata sidecars (issue #684); see
    /// `volamos_core::vfs::Vfs::sidecars_enabled`.
    no_sidecars: Vec<String>,
    /// `--path`/`PATH`: the command search path, Amiga directories; see
    /// `volamos_core::dispatch::Runtime::set_command_dirs`.
    path: Vec<String>,
    /// `--timeout`/`TIMEOUT` and `--max-instructions`/`MAX_INSTRUCTIONS`
    /// (issue #453); see [`run_limits`].
    timeout: Option<f64>,
    max_instructions: Option<u64>,
    /// `--date`/`DATE`, `--date-advance`/`DATE_ADVANCE` (issue #454): the
    /// guest's wall clock; see [`wall_clock`].
    date: Option<i64>,
    date_advance: bool,
    cwd: Option<String>,
    auto_assign_root: Option<PathBuf>,
    /// `--libs-dir` (CLI-only, like `sanitize`/`clock_mhz` above --
    /// kept out of `config::Overrides` deliberately: swapping a native
    /// library implementation for real, unvalidated 68k code is exactly
    /// the kind of thing a stale `~/.volamos`/`.volamos` shouldn't be
    /// able to silently turn on for every future run in that directory).
    /// `vfs_config_from_opts` mounts it onto
    /// [`volamos_core::dispatch::LIBS_DIR_OVERRIDE_VOLUME`] when set.
    libs_dir: Option<PathBuf>,
    /// `--cpu-library` (CLI-only, see [`LibraryFlags`]): a real
    /// `68040.library`/`68060.library` to open before the program runs, as
    /// `SetPatch` does at boot, in place of the CPU's own FPSP/ISP
    /// emulation. `vfs_config_from_opts` mounts its directory onto
    /// [`CPU_LIBRARY_VOLUME`] so `OpenLibrary` can resolve it.
    cpu_library: Option<PathBuf>,
    stack_size: u32,
    /// Length of the primary RAM segment -- the gap-free run from address
    /// 0, where the guest stack lives (the old `--ram` meaning).
    ram_size: u32,
    /// The guest memory map (issue #332): `--ram` (legacy single range),
    /// the `--chip`/`--fast`/... flags, or the `--cpu`'s default.
    layout: volamos_core::memmap::MemoryLayout,
    cpu_type: CpuType,
    /// Set by [`resolve_cpu_and_fpu`] (issue #167) when an
    /// explicit `--cpu 68040 --no-fpu` (or `FPU=false` in a config
    /// file) got silently substituted to `cpu_type ==
    /// CpuType::M68EC040` -- "silently" only inside [`resolve`] itself;
    /// [`run`] checks this and prints a one-line note, since
    /// reinterpreting what `--cpu` named without saying so would be
    /// its own kind of surprise. `false` for every other combination,
    /// including a plain `--cpu 68040` (FPU present, no substitution
    /// needed) and an already-FPU-less `--cpu 68ec040`/`68lc040`
    /// (nothing to substitute).
    cpu_fpu_substituted: bool,
    /// The *resolved* FPU presence ([`resolve_cpu_and_fpu`], issues
    /// #167/#174): defaults to `true` for the full `M68040`/`M68060`
    /// (their on-die FPU is always there on real hardware), `false`
    /// for every other model; an explicit `--fpu`/`--no-fpu` (or a
    /// config file's `FPU=`) overrides either default.
    fpu: bool,
    jit: bool,
    /// See [`JitSource`]. `Default` whenever `jit` is `false`; otherwise
    /// names which source (`--jit` or a config file's `JIT=true`) is
    /// responsible, for [`check_clock_mhz_jit`]'s error message.
    jit_source: JitSource,
    /// `--sanitize`: installs a [`volamos_core::sanitize::ShadowMap`] on
    /// the guest [`FlatMemory`] and forces the JIT off (see [`run`]) --
    /// see `volamos_core::sanitize`'s module doc for the detector
    /// itself. Off by default; CLI-only, like `net` below (not a
    /// `~/.volamos`/`.volamos` config key) -- kept out of
    /// `config::Overrides` deliberately, so enabling extra diagnostic
    /// overhead/behavior-changing instrumentation is always an explicit,
    /// per-invocation choice rather than something a stale config file
    /// silently turns on. See [`InstrumentationOptions`] for the family.
    sanitize: InstrumentationOptions,
    /// `--clock-mhz N` (issue #102): install an emulated clock rate of
    /// `N` MHz and switch `timer.device`'s `ReadEClock` from host
    /// wall-clock time to time derived from the CPU's own emulated
    /// cycle count at that rate -- see
    /// [`volamos_core::backend::M68kCpu::set_clock_mhz`]'s doc for the
    /// full mechanism and [`volamos_core::exectask::read_eclock_handler`]
    /// for why the *rate* `ReadEClock` reports in `D0` is unaffected by
    /// this. `None` (the default) is unchanged host-clock behavior.
    ///
    /// CLI-only, like `sanitize`/`net` -- kept out of
    /// `config::Overrides` deliberately: this changes what a guest
    /// program's own timing measurements *mean* (emulated time instead
    /// of real time), which is exactly the kind of thing a stale
    /// `~/.volamos`/`.volamos` shouldn't be able to silently flip on for
    /// every future run in that directory.
    ///
    /// Mutually exclusive with `jit` and with `sanitize.enabled`: see
    /// [`check_clock_mhz_jit`]/[`check_clock_mhz_sanitize`].
    clock_mhz: Option<f64>,
    /// `--cache` (issue #148): model a direct-mapped instruction cache
    /// sized by `cpu_type` (see [`icache_size_for_cpu`]) so cache
    /// hit/miss timing shows up under `--clock-mhz` instead of every
    /// fetch being treated as a free hit -- see
    /// [`volamos_core::memory::FlatMemory::enable_icache`] for the
    /// model itself. `false` (the pre-#148 behavior) by default;
    /// CLI-only, like `clock_mhz`/`fpsp`/`net` above -- kept
    /// out of `config::Overrides` for the same reason: this changes
    /// what a `--clock-mhz` benchmark number *means*, which a stale
    /// `~/.volamos`/`.volamos` shouldn't be able to silently flip on.
    cache: bool,
    /// `--mem-wait` (issue #148): `(read line-fill clocks, write
    /// clocks)` for the modeled data cache and memory latency, or
    /// `None` (the default) for the ideal zero-wait-state memory every
    /// `--clock-mhz` run modeled before this existed. See
    /// [`parse_mem_wait`] for the accepted spellings and
    /// [`volamos_core::memory::FlatMemory::enable_mem_timing`] for the
    /// model. CLI-only, like `cache`/`clock_mhz` above.
    mem_wait: Option<MemWaitModel>,
    /// `--fpsp` (issue #129, extended to `--cpu 68040` by issue
    /// #217): software-emulate the real-68060 "unimplemented
    /// instruction" set (most FPU transcendentals plus MOVEP/CHK2/CMP2/
    /// misaligned-CAS2/64-bit-MUL-DIV) or the real-68040 one (a smaller,
    /// differently composed set -- FINT/FINTRZ/FSCALE plus the
    /// transcendentals, but no integer ops; FABS/FNEG/FSQRT stay native
    /// unlike on the 060) instead of trapping -- see
    /// [`volamos_core::backend::M68kCpu::set_emulate_unimplemented_060`]/
    /// [`volamos_core::backend::M68kCpu::set_emulate_unimplemented_040`]'s
    /// docs for the full mechanism, including why the 040 one needs an
    /// unconditional call regardless of this flag's value. Only
    /// meaningful with `--cpu 68060`/`68040`; a no-op for every other
    /// `--cpu` model, since the `m68k` crate's own trap gates are each
    /// keyed on their own exact `CpuType`. `--fpsp=data` emulates only
    /// the package's work that depends on the operands, and leaves the
    /// rest trapping -- see [`Fpsp`].
    ///
    /// [`Fpsp::Off`] (real-hardware-faithful trapping, matching every other
    /// `--cpu` model's default behavior) by default; CLI-only, like
    /// `sanitize`/`net`/`clock_mhz` above -- kept out of
    /// `config::Overrides` deliberately, since silently swapping real
    /// hardware behavior (a trap) for software emulation is exactly the
    /// kind of thing a stale `~/.volamos`/`.volamos` shouldn't be able
    /// to turn on for every future run in that directory.
    fpsp: Fpsp,
    /// `--stack-report`: track and print each distinct stack region's
    /// high-water-mark usage at exit -- see
    /// [`volamos_core::dispatch::Runtime::enable_stack_report`]'s doc for
    /// the mechanism. `false` by default; CLI-only, like
    /// `sanitize`/`clock_mhz`/`cache`/`fpsp` above, for the same
    /// reason: diagnostic instrumentation, not something a stale
    /// `~/.volamos`/`.volamos` should be able to silently turn on.
    stack_report: bool,
    /// `--net[=MODE]`: whether the guest gets `bsdsocket.library`, and
    /// what its sockets reach. CLI-only: see `config::Overrides::net`.
    net: Net,
    /// `--term-escapes`/`TERM_ESCAPES` and `--term-charset`/
    /// `TERM_CHARSET`, still unresolved: [`set_terminal_filter`] decides
    /// what `auto` means once, for every run in the process.
    term_escapes: config::TermSetting,
    term_charset: config::TermSetting,
    /// `--key`/`KEY` settings (`HOSTKEY=AMIGAKEY`), in order, applied
    /// over the default key mapping: see `volamos_core::termin::KeyMap`.
    keys: Vec<String>,
    /// [`Self::guest_args`] exactly as the OS passed them (issue #449),
    /// which needn't be UTF-8. Filled from `guest_args` by [`resolve`];
    /// `main` replaces it with the real thing.
    guest_args_os: Vec<std::ffi::OsString>,
    /// The built-in defaults layer's own lazy-creation bookkeeping
    /// (issue #43), if that layer is active -- passed straight through
    /// to [`vfs_config_from_opts`]'s `VfsConfig`. Empty whenever
    /// `--no-defaults`/`DEFAULTS=false` disabled it, or (in tests) when
    /// `Options` was built via [`parse_args`] rather than real config
    /// loading.
    lazy_volumes: Vec<volamos_core::vfs::LazyVolume>,
    /// Whether, with no `--cwd`/`CWD`, the guest starts in the host's current
    /// directory (issue #518): on unless `--no-defaults`/`DEFAULTS=false`.
    host_cwd: bool,
    /// Host directories to remove once this run (and any nested runs
    /// sharing its `VfsConfig`) is over -- the defaults layer's
    /// ephemeral `RAM:` root. `main` reads this directly after `run`
    /// returns; see [`volamos_core::vfs::VfsConfig::ephemeral_dirs`]'s
    /// doc for why cleanup can't just be a `Drop` impl.
    ephemeral_dirs: Vec<PathBuf>,
}

impl Options {
    /// Whether any VFS-related flag or setting was given at all -- if
    /// not, `run` doesn't install a [`Vfs`] on the [`Runtime`]. Since
    /// issue #43, `main` unconditionally merges in
    /// `config::built_in_defaults`'s `SYS:`/`RAM:` layer before
    /// `resolve` ever builds an `Options` (unless `--no-defaults`/
    /// `DEFAULTS=false` disabled it), so `self.volumes` is non-empty --
    /// and this returns `true` -- for an ordinary zero-flag invocation
    /// too now; pre-T13's original "nothing at all was configured"
    /// behavior is what `--no-defaults` restores.
    fn wants_vfs(&self) -> bool {
        !self.volumes.is_empty()
            || !self.assigns.is_empty()
            || self.cwd.is_some()
            || self.auto_assign_root.is_some()
            || self.libs_dir.is_some()
            || self.cpu_library.is_some()
    }
}

/// Parses a `-V`/`--volume NAME:hostdir` argument.
fn parse_volume_arg(s: &str) -> Result<(String, PathBuf), String> {
    let (name, hostdir) = split_name_value("-V", s)?;
    Ok((name.to_string(), PathBuf::from(hostdir)))
}

/// Parses a `-a`/`--assign NAME:target[+target...]` argument.
fn parse_assign_arg(s: &str) -> Result<(String, Vec<String>), String> {
    let (name, targets) = split_name_value("-a", s)?;
    Ok((
        name.to_string(),
        targets.split('+').map(str::to_string).collect(),
    ))
}

/// Parses a `--term-escapes` value.
fn parse_term_escapes_arg(s: &str) -> Result<config::TermSetting, String> {
    config::parse_term_setting("--term-escapes", s)
}

/// Parses a `--term-charset` value.
fn parse_term_charset_arg(s: &str) -> Result<config::TermSetting, String> {
    config::parse_term_setting("--term-charset", s)
}

/// Checks a `--key HOSTKEY=AMIGAKEY` setting (it is applied later, in
/// order, by `volamos_core::termin::KeyMap::set`).
fn parse_key_arg(s: &str) -> Result<String, String> {
    volamos_core::termin::KeyMap::default().set(s)?;
    Ok(s.to_string())
}

/// Parses a `--date WHEN` argument.
fn parse_date_arg(s: &str) -> Result<i64, String> {
    config::parse_date("--date", s)
}

/// Parses a `--timeout SECONDS` argument.
fn parse_timeout_arg(s: &str) -> Result<f64, String> {
    config::parse_timeout("--timeout", s)
}

/// Parses a `--max-instructions N` argument.
fn parse_max_instructions_arg(s: &str) -> Result<u64, String> {
    config::parse_instruction_count("--max-instructions", s)
}

/// Parses a `--path DIR` argument.
fn parse_path_arg(s: &str) -> Result<String, String> {
    config::path_dir(s).map_err(|e| e.replace("PATH", "--path"))
}

/// Parses a `--read-only NAME` argument.
fn parse_read_only_arg(s: &str) -> Result<String, String> {
    config::read_only_name(s).map_err(|e| e.replace("READ_ONLY", "--read-only"))
}

/// Parses a `--no-sidecars NAME` argument.
fn parse_no_sidecars_arg(s: &str) -> Result<String, String> {
    config::no_sidecars_name(s).map_err(|e| e.replace("NO_SIDECARS", "--no-sidecars"))
}

/// Parses a `--var NAME=VALUE` argument.
fn parse_var_arg(s: &str) -> Result<(String, String), String> {
    let (name, value) = split_var("--var", s)?;
    Ok((name.to_string(), value.to_string()))
}

/// Thin `--stack`-flavored wrapper around [`parse_byte_size`], for use as a
/// clap `value_parser` (which only passes the value string, not a flag
/// name).
fn parse_stack_size_arg(s: &str) -> Result<u32, String> {
    parse_byte_size("--stack", s)
}

/// One `--chip`/`--fast`/`--slow`/`--accel`/`--z3` value parser each, so
/// an error names the flag the user actually typed.
macro_rules! region_size_parsers {
    ($($name:ident => $flag:literal),* $(,)?) => {
        $(fn $name(s: &str) -> Result<u32, String> {
            parse_byte_size($flag, s)
        })*
    };
}
region_size_parsers! {
    parse_chip_arg => "--chip",
    parse_fast_arg => "--fast",
    parse_slow_arg => "--slow",
    parse_accel_arg => "--accel",
    parse_z3_arg => "--z3",
}

/// Thin `--ram`-flavored wrapper around [`parse_byte_size`]; see
/// [`parse_stack_size_arg`].
fn parse_ram_size_arg(s: &str) -> Result<u32, String> {
    parse_byte_size("--ram", s)
}

/// Parses a `--sanitize-ignore-pc ADDR` value: decimal, or hex with a `0x`/
/// `0X` prefix.
fn parse_ignore_pc_arg(s: &str) -> Result<u32, String> {
    let hex = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X"));
    match hex {
        Some(digits) => u32::from_str_radix(digits, 16),
        None => s.parse::<u32>(),
    }
    .map_err(|_| format!("--sanitize-ignore-pc: '{s}' isn't a valid address"))
}

/// clap derive CLI surface. Every optional setting is deliberately
/// `Option<T>`/absent-by-default (bool pairs resolve to `Option<bool>` by
/// hand after parsing, see [`cli_to_raw`]) -- clap itself is never given a
/// default value for any of these, so [`config::Overrides`]'s own
/// "explicitly set on the CLI vs. left at its built-in default" merge
/// semantics (see `crate::config`'s module doc and [`resolve`]) keep
/// working unchanged.
///
/// `program`/`guest_args` are the one place this *isn't* true: `program` is
/// genuinely required (clap reports a standard "required argument missing"
/// error if it's absent), and the positional-parsing split between them is
/// the load-bearing part of requirement 1 -- see `guest_args`'s own doc.
#[derive(Parser, Debug)]
#[command(
    name = "volamos",
    version,
    // clap's auto-generated --version flag defaults to a `-V` short alias
    // too, which collides with our own `-V`/`--volume` -- disable the
    // auto flag and re-add it below as `--version` only (long form,
    // matching this project's documented spelling -- `-V` has always
    // meant `--volume` here).
    disable_version_flag = true,
    about = "Runs an AmigaOS CLI hunk executable under volamos.",
    long_about = "Runs an AmigaOS CLI hunk executable under volamos, loading it as a classic \
                  \"hunk\" format program and running it against volamos's own fake-library \
                  dispatch runtime. volamos exits with the guest program's own exit code.",
    after_long_help = "By default (see --defaults above), SYS:, C:, S:, LIBS:, DEVS:, ENVARC:, \
                        RAM:, T:, and ENV: all resolve out of the box, backed by empty host \
                        directories created only on first actual use (SYS: persists across runs \
                        under --volumes-dir; RAM:/T:/ENV: are a fresh, per-process temp \
                        directory, removed when this run ends). Any other name still fails \
                        cleanly with an IoErr -- a typo isn't silently treated as a new empty \
                        volume. With --no-defaults (or if none of -V/-a/--cwd/--auto-assign/the \
                        defaults apply), no volume/assign filesystem is installed at all: \
                        dos.library path-based calls (Open, Lock, Examine, ...) fail cleanly \
                        with an IoErr; Input/Output/PutStr/IoErr/SetIoErr work either way.\n\n\
                        ~/.volamos supplies default values for the flags above (KEY=value \
                        lines, e.g. STACK=256K, DEFAULTS=false, VOLUMES_DIR=/path); a .volamos \
                        next to <program> (in its own directory) overrides it; a .volamos in \
                        the current directory overrides both; explicit flags on this command \
                        line win over all three. Relative VOLUME/AUTO_ASSIGN/VOLUMES_DIR paths \
                        in a config file resolve against that file's own directory. See the \
                        Configuration page in the docs."
)]
struct Cli {
    /// Start <program> as Workbench does: no CLI, a WBStartup message; [args...] are project files
    #[arg(
        long = "workbench",
        action = ArgAction::SetTrue,
        help_heading = "Machine",
        long_help = "Start <program> the way Workbench starts a tool: its process has no CLI \
                      (pr_CLI is 0), A0/D0 are 0, and a WBStartup message is waiting on its \
                      process port, as the C runtimes' startup code (libnix, newlib, clib2) \
                      expects. The [args...] after <program> are project files, not a command \
                      line: they become further entries of the message's argument list. The \
                      program's directory and each file's directory must be under a volume \
                      (see -V). CON: and RAW: open the host's console. The program is loaded \
                      as a seglist, so --sanitize reports carry no source locations."
    )]
    workbench: bool,

    /// Run <program> as an AmigaDOS Shell (a real `L:Shell-Seg`)
    #[arg(
        long = "shell",
        conflicts_with = "workbench",
        action = ArgAction::SetTrue,
        help_heading = "Machine",
        long_help = "Run <program> as an AmigaDOS Shell, interactively: <program> is a Shell \
                      segment (the `shell` module of a Kickstart 3.x ROM, cut out with \
                      tools/extract_rom_shell.py -- volamos ships none). You get the Shell's \
                      prompt and can run its built-ins, commands from the volumes you gave, \
                      scripts and redirection; Ctrl+D at the prompt ends it. The return code \
                      is the last command's. Experimental: no aliases, `Run`, pipes or \
                      second Shell yet. See the Command-Line Reference in the docs."
    )]
    shell: bool,

    /// Log each emulated library call to stderr
    #[arg(
        short = 'v',
        long = "verbose",
        action = ArgAction::SetTrue,
        help_heading = "Logging",
        long_help = "Log each emulated library call to stderr (library name, LVO, and handler \
                      name)."
    )]
    verbose: bool,

    /// SnoopDos-style: log every opened library/file to stderr
    #[arg(
        short = 's',
        long = "snoop",
        action = ArgAction::SetTrue,
        help_heading = "Logging",
        long_help = "SnoopDos-style lighter-weight alternative to --verbose: logs only \
                      resource-opening calls (OpenLibrary/OldOpenLibrary, Open) -- what was \
                      requested and whether it resolved to a real/unimplemented library or \
                      succeeded/failed for a file. Both can be given together, in which case \
                      --verbose wins (its per-call output already includes the same detail \
                      inline)."
    )]
    snoop: bool,

    /// Map an Amiga volume NAME: onto a host directory (repeatable)
    #[arg(
        short = 'V',
        long = "volume",
        value_name = "NAME:hostdir",
        value_parser = parse_volume_arg,
        help_heading = "Filesystem"
    )]
    volume: Vec<(String, PathBuf)>,

    /// Expose a disk image as a scsi.device unit (repeatable)
    #[arg(
        short = 'D',
        long = "disk",
        value_name = "IMAGE[,rw][,unit=N]",
        value_parser = volamos_core::diskimage::DiskImageSpec::parse,
        help_heading = "Filesystem",
        long_help = "Expose the raw disk image IMAGE (an ADF, HDF or hard-disk image) to \
                      the guest as a scsi.device unit, which a program opens with \
                      OpenDevice(\"scsi.device\", UNIT, ...) and reads and writes by sector. \
                      The image is read-only unless you add ,rw, and its file is locked \
                      while volamos runs. Units are numbered from 0 in the order given; \
                      ,unit=N picks one (0..=99). Repeatable. Also the DISK= config key."
    )]
    disk: Vec<volamos_core::diskimage::DiskImageSpec>,

    /// Assign NAME: to one or more Amiga path targets (repeatable)
    #[arg(
        short = 'a',
        long = "assign",
        value_name = "NAME:target[+target...]",
        value_parser = parse_assign_arg,
        help_heading = "Filesystem",
        long_help = "Assign NAME: to one or more Amiga path targets, joined with '+' for a \
                      multi-assign search order (repeatable)."
    )]
    assign: Vec<(String, Vec<String>)>,

    /// Make a volume or assign read-only to the program (repeatable)
    #[arg(
        long = "read-only",
        value_name = "NAME",
        value_parser = parse_read_only_arg,
        help_heading = "Filesystem",
        long_help = "Make the volume or assign NAME (from -V, -a, a config file or the \
                      defaults, such as SYS) read-only to the program (repeatable): it can \
                      read there, but anything that would create, delete, rename, write or \
                      change the protection, comment or date of an object fails with \
                      ERROR_DISK_WRITE_PROTECTED, and Info reports the volume as read only. \
                      Protection follows the host directories NAME stands for, however the \
                      program reaches them."
    )]
    read_only: Vec<String>,

    /// Keep no .uaem metadata sidecar files on a volume or assign, or * for all (repeatable)
    #[arg(
        long = "no-sidecars",
        value_name = "NAME",
        value_parser = parse_no_sidecars_arg,
        help_heading = "Filesystem",
        long_help = "Keep no `<name>.uaem` metadata sidecar files (the protection bits, \
                      comment and date a host file cannot hold) for the volume or assign NAME \
                      (from -V, -a, a config file or the defaults, such as SYS), or for every \
                      volume and assign with `*` (repeatable). An existing sidecar there is not \
                      read; SetProtection, SetComment and SetFileDate succeed and store \
                      nothing, so a program can still call them; none is created, and Rename \
                      and Delete leave an existing one alone. The setting follows the host \
                      directories NAME stands for, so an assign to a subdirectory covers just \
                      that tree."
    )]
    no_sidecars: Vec<String>,

    /// Add a directory to the command search path (repeatable)
    #[arg(
        long = "path",
        value_name = "DIR",
        value_parser = parse_path_arg,
        help_heading = "Filesystem",
        long_help = "Add Amiga directories to the command search path (repeatable). A bare command name given to System(), Execute() or \
                      Run is looked for in the current directory, then in these directories \
                      in the order given, then in C:, as a Shell does with the list the Path \
                      command builds. A guest's own Path ADD/RESET edits the same list."
    )]
    path: Vec<String>,

    /// Set the guest's wall clock, frozen at WHEN (a Unix time or an ISO date-time, UTC)
    #[arg(
        long = "date",
        value_name = "WHEN",
        value_parser = parse_date_arg,
        help_heading = "Execution",
        long_help = "Set the guest's wall clock to WHEN and keep it there, so a build that \
                      embeds the time comes out the same each run. WHEN is Unix seconds or an \
                      ISO date and time (2026-01-31T12:30:45, the time optional), taken as UTC; \
                      the guest then reads UTC whatever the host's zone, so a date typed here \
                      is the date it shows. DateStamp, GetSysTime, the battery clock and \
                      CurrentTime all follow; ReadEClock does not (--clock-mhz makes that \
                      deterministic). When --date is not given, SOURCE_DATE_EPOCH in the \
                      environment does the same. A program that waits for the date to change \
                      needs --date-advance."
    )]
    date: Option<i64>,

    /// With --date or SOURCE_DATE_EPOCH, let the clock run on from there
    #[arg(
        long = "date-advance",
        help_heading = "Execution",
        long_help = "With --date (or SOURCE_DATE_EPOCH), start the clock at that time but let \
                      it advance with the host's elapsed time instead of standing still, for a \
                      program that compares dates across a Delay. The run is then no longer \
                      byte-reproducible. An error without --date or SOURCE_DATE_EPOCH."
    )]
    date_advance: bool,

    /// Stop the run after SECONDS of host time (exit 97)
    #[arg(
        long = "timeout",
        value_name = "SECONDS",
        value_parser = parse_timeout_arg,
        help_heading = "Execution",
        long_help = "Stop the run after SECONDS of host (wall-clock) time, fractions allowed. \
                      volamos prints where the program was and exits 97, so a harness can \
                      tell a run that took too long from one that failed. A program blocked \
                      in a host call (reading the console, waiting on a socket) is ended a \
                      second later without the guest location."
    )]
    timeout: Option<f64>,

    /// Stop the run after N guest instructions (exit 97)
    #[arg(
        long = "max-instructions",
        value_name = "N",
        value_parser = parse_max_instructions_arg,
        help_heading = "Execution",
        long_help = "Stop the run after N guest instructions (K, M and G suffixes count in \
                      thousands, millions and billions), counted across the program and \
                      everything it runs with System() or Execute(). Unlike --timeout this \
                      doesn't depend on the host's speed or load: the same program and input \
                      stop at the same instruction every run. volamos prints where the \
                      program was and exits 97."
    )]
    max_instructions: Option<u64>,

    /// Start the program with local shell variable NAME set to VALUE (repeatable)
    #[arg(
        long = "var",
        value_name = "NAME=VALUE",
        value_parser = parse_var_arg,
        help_heading = "Environment",
        long_help = "Start the program with the local shell variable NAME set to VALUE \
                      (repeatable), as if it had called SetVar(NAME, VALUE, -1, LV_VAR) \
                      first: GetVar and FindVar see it. The value is everything after the \
                      first '=', and may be empty. Names are case-insensitive; if a name is \
                      given more than once, the last one wins. A program it starts with \
                      System()/Execute() or CreateNewProc gets a copy."
    )]
    var: Vec<(String, String)>,

    /// Translate the program's Amiga console control sequences for the terminal
    #[arg(
        long = "term-escapes",
        value_name = "auto|on|off",
        value_parser = parse_term_escapes_arg,
        help_heading = "Terminal",
        long_help = "Translate the Amiga console control sequences in the program's output \
                      (the single-byte CSI 0x9B and ESC [) into what a host terminal \
                      understands, and drop the Amiga-only ones, so cursor movement, erasing \
                      and colours work instead of showing as garbage. auto (the default) does \
                      this only when stdout is a terminal, so redirected output stays \
                      byte-exact; on always does; off never does."
    )]
    term_escapes: Option<config::TermSetting>,

    /// Convert the program's Latin-1 console output to UTF-8
    #[arg(
        long = "term-charset",
        value_name = "auto|on|off",
        value_parser = parse_term_charset_arg,
        help_heading = "Terminal",
        long_help = "Convert the program's output from the Amiga's ISO-8859-1 (Latin-1) to \
                      UTF-8, so accented letters and symbols show correctly. auto (the \
                      default) does this only when stdout is a terminal and the locale \
                      (LC_ALL, LC_CTYPE or LANG) is UTF-8, so redirected output stays \
                      byte-exact; on always does; off never does."
    )]
    term_charset: Option<config::TermSetting>,

    /// Map a host terminal key to an Amiga key, e.g. F12=HELP (repeatable)
    #[arg(
        long = "key",
        value_name = "HOSTKEY=AMIGAKEY",
        value_parser = parse_key_arg,
        help_heading = "Terminal",
        long_help = "Make a host terminal key type an Amiga key in raw mode (repeatable), \
                      e.g. --key F12=HELP for the Help key a PC keyboard lacks. Either side \
                      can have a Shift+ prefix. Host keys: Up, Down, Right, Left, Home, End, \
                      Insert, Delete, PageUp, PageDown, Tab, Backspace, F1-F20. Amiga keys \
                      are the NDK's RAWKEY_ names without the prefix, such as HELP, F11, \
                      CRSRUP, DEL. Needs --term-escapes."
    )]
    key: Vec<String>,

    /// Initial guest current directory
    #[arg(
        long = "cwd",
        value_name = "AMIGAPATH",
        help_heading = "Filesystem",
        long_help = "Initial guest current directory. Default: the host's current directory, so a \
                      relative name means what it does in a shell: inside a volume that \
                      covers it if there is one (WORK:src/foo), else in a volume WORK: made \
                      for it (not made if you already have a WORK:, which keeps the old \
                      default). With --no-defaults: the first -V volume's root if any -V was \
                      given, else the first -a assign's root, else \"root:\" (relying on \
                      --auto-assign to resolve it)."
    )]
    cwd: Option<String>,

    /// Fall back to `<HOSTDIR>/NAME` for any otherwise unknown volume/assign NAME:
    #[arg(
        long = "auto-assign",
        value_name = "HOSTDIR",
        help_heading = "Filesystem"
    )]
    auto_assign: Option<PathBuf>,

    /// Enable the built-in standard-volume defaults layer (default: on)
    #[arg(
        long = "defaults",
        action = ArgAction::SetTrue,
        overrides_with = "no_defaults",
        help_heading = "Filesystem",
        long_help = "Whether the built-in standard-volume defaults (SYS:/RAM: and the standard \
                      C:/S:/LIBS:/DEVS:/ENVARC:/T:/ENV: assigns onto them) apply (default: on). \
                      An explicit -V/-a for the same NAME: always overrides the matching \
                      default, exactly like any other higher-precedence source."
    )]
    defaults: bool,

    /// Disable the built-in standard-volume defaults layer
    #[arg(
        long = "no-defaults",
        action = ArgAction::SetTrue,
        overrides_with = "defaults",
        help_heading = "Filesystem"
    )]
    no_defaults: bool,

    /// Where the default SYS: volume lives on the host (default ~/.volamos.d/volumes)
    #[arg(
        long = "volumes-dir",
        value_name = "HOSTDIR",
        help_heading = "Filesystem",
        long_help = "Where the default SYS: volume lives on the host (default \
                      ~/.volamos.d/volumes); ignored with --no-defaults."
    )]
    volumes_dir: Option<PathBuf>,

    /// Load a real 68k library from HOSTDIR instead of this runtime's own implementation
    #[arg(
        long = "libs-dir",
        value_name = "HOSTDIR",
        help_heading = "Filesystem",
        long_help = "Load a real 68k library file from HOSTDIR instead of volamos's native \
                     implementation, for any library whose filename matches an Amiga library \
                     name exactly (e.g. HOSTDIR/utility.library). A library not found there \
                     falls back to this runtime's normal resolution, unchanged. dos.library \
                     and exec.library are always volamos's own, with a warning if HOSTDIR has \
                     one. A library \
                     found there but structurally invalid (no Resident/romtag, not \
                     RTF_AUTOINIT, ...) is a hard error, not a silent fallback -- useful for \
                     testing a program against a real library implementation, or validating a \
                     replacement library (e.g. a custom graphics.library) against real guest \
                     programs."
    )]
    libs_dir: Option<PathBuf>,

    /// Open a real 68040/68060 library before the program runs, in place of the built-in FPSP
    #[arg(
        long = "cpu-library",
        value_name = "FILE",
        conflicts_with_all = ["fpsp", "fpsp_emulate_old_spelling"],
        help_heading = "Machine",
        long_help = "Open the real 68040.library or 68060.library FILE (68k code, from your \
                     own Amiga system or an archive such as MMULib) before the program \
                     starts, as SetPatch does at boot, so its own FPSP/ISP handlers deal with \
                     what the CPU left out of silicon instead of volamos's built-in emulation \
                     (compare --fpsp, which this cannot be combined with). The \
                     library runs as real code: its init needs mmu.library, found the \
                     ordinary way through LIBS: (-a LIBS:DIR, or --libs-dir), and a stand-in \
                     input.device is placed on the device list for it. If the library cannot \
                     be opened the run ends with an error (exit 98) rather than running the \
                     program against a half-set-up CPU. Use with the matching --cpu 68040 or \
                     --cpu 68060; --no-jit is advisable."
    )]
    cpu_library: Option<PathBuf>,

    /// Guest stack size in bytes (default 65536); may be suffixed K (KiB) or M (MiB)
    #[arg(
        long = "stack",
        value_name = "SIZE",
        value_parser = parse_stack_size_arg,
        help_heading = "Machine",
        long_help = "Guest stack size in bytes (default 65536); SIZE may be suffixed K (KiB) or \
                      M (MiB), e.g. 256K. Values below the runtime's minimum are silently \
                      clamped up to it, mirroring real AmigaOS's own stack-size clamp."
    )]
    stack: Option<u32>,

    /// Total RAM as one chip+fast range (default: the CPU's layout, see --chip); K/M suffixes
    #[arg(
        long = "ram",
        value_name = "SIZE",
        value_parser = parse_ram_size_arg,
        help_heading = "Machine",
        long_help = "Total RAM in bytes as one range: chip RAM for the first 2M and one block of \
                      fast RAM above it; same K/M suffix syntax as --stack. Without --ram the \
                      memory map follows the --cpu (see --chip, --fast, --slow, --accel, --z3). \
                      --stack must leave real room within this for the loaded program and the \
                      runtime's own guest heap. Above 16M needs --cpu 68020 or later: a \
                      68000/68010 cannot address more than that. Cannot be combined with the \
                      region flags."
    )]
    ram: Option<u32>,

    /// Chip RAM size (default 2M); K/M suffixes. Unset classes keep the CPU's defaults
    #[arg(
        long = "chip",
        value_name = "SIZE",
        value_parser = parse_chip_arg,
        help_heading = "Machine",
        long_help = "Chip RAM size (default 2M, the most any ECS/AGA machine has), at address 0; \
                      same K/M suffix syntax as --stack. Classes you don't name keep the \
                      --cpu's default (24-bit CPUs: 8M --fast + 1.5M --slow; 32-bit CPUs: 8M \
                      --fast + 64M --accel); a size of 0 removes a class. Cannot be combined \
                      with --ram."
    )]
    chip: Option<u32>,

    /// Zorro II fast RAM size (default 8M), at $200000; 0 removes it
    #[arg(
        long = "fast",
        value_name = "SIZE",
        value_parser = parse_fast_arg,
        help_heading = "Machine",
        long_help = "Zorro II fast RAM size (default 8M, at $200000-$9FFFFF, the most that window \
                      holds); 0 removes it. See --chip."
    )]
    fast: Option<u32>,

    /// Slow RAM size at $C00000 (default 1.5M on 24-bit CPUs, none on 32-bit); 0 removes it
    #[arg(
        long = "slow",
        value_name = "SIZE",
        value_parser = parse_slow_arg,
        help_heading = "Machine",
        long_help = "Slow (\"ranger\") RAM size at $C00000-$D7FFFF, up to 1.5M; default 1.5M for a \
                      68000/68010, none for 32-bit CPUs. See --chip."
    )]
    slow: Option<u32>,

    /// CPU-board RAM size at $08000000 (default 64M on 32-bit CPUs); 0 removes it
    #[arg(
        long = "accel",
        value_name = "SIZE",
        value_parser = parse_accel_arg,
        help_heading = "Machine",
        long_help = "Accelerator (CPU-board) RAM size at $08000000, up to 128M; default 64M for \
                      68020 and later, none for a 68000/68010 (24-bit address bus). See --chip."
    )]
    accel: Option<u32>,

    /// Zorro III RAM size at $10000000 (default none); 32-bit CPUs only
    #[arg(
        long = "z3",
        value_name = "SIZE",
        value_parser = parse_z3_arg,
        help_heading = "Machine",
        long_help = "Zorro III RAM size at $10000000-$7FFFFFFF (default none); needs a 32-bit \
                      --cpu (68020 or later). See --chip."
    )]
    z3: Option<u32>,

    /// Emulated CPU (default 68000)
    #[arg(
        long = "cpu",
        value_name = "MODEL",
        value_parser = parse_cpu_type_arg,
        help_heading = "Machine",
        long_help = "Emulated CPU (default 68000): 68000, 68010, 68020, 68ec020, 68030, \
                      68ec030, 68040, 68ec040, 68lc040, 68060, or scc68070."
    )]
    cpu: Option<CpuType>,

    /// Fit a coprocessor FPU (default: no FPU, except --cpu 68040/68060 whose on-die FPU defaults present)
    #[arg(
        long = "fpu",
        action = ArgAction::SetTrue,
        overrides_with = "no_fpu",
        help_heading = "Machine",
        long_help = "Whether a coprocessor FPU is fitted. Only meaningful for --cpu 68020/68030 \
                      (default: no FPU there) -- earlier models have no coprocessor interface \
                      at all, so F-line (FPU) instructions always trap on them regardless. The \
                      full 68040 and 68060 always have their on-die FPU on real hardware, so \
                      the FPU defaults *present* for those two (issues #167/#174) and --fpu is \
                      a harmless no-op."
    )]
    fpu: bool,

    /// Don't fit a coprocessor FPU
    #[arg(
        long = "no-fpu",
        action = ArgAction::SetTrue,
        overrides_with = "fpu",
        help_heading = "Machine",
        long_help = "Don't fit a coprocessor FPU; the default for --cpu 68020/68030 (and \
                      meaningless below those). Combined with --cpu 68040 (issue #167), runs \
                      as --cpu 68ec040 instead (printing a note) -- that model really has no \
                      FPU, unlike the full 68040, which always has its on-die FPU on real \
                      hardware; pass --cpu 68ec040 or --cpu 68lc040 directly to skip the note. \
                      Combined with --cpu 68060, selects the genuinely FPU-less \
                      68LC060/68EC060 (the full 68060's on-die FPU otherwise defaults \
                      present, issue #174)."
    )]
    no_fpu: bool,

    /// Software-emulate what a 68040/68060 leaves to its software package instead of trapping (off by default)
    #[arg(
        long = "fpsp",
        value_name = "WHAT",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "full",
        value_enum,
        help_heading = "Machine",
        long_help = "Software-emulate the instructions a real 68040/68060 removed from silicon \
                      -- on the 68060, most FPU transcendentals (FSIN/FCOS/FATAN/FETOX/FLOGN/\
                      FMOD/FSCALE/FGETEXP/FGETMAN/FSINCOS/...) plus a handful of integer ops \
                      (MOVEP, CHK2/CMP2, misaligned CAS/CAS2, 64-bit MUL/DIV); on the 68040, a \
                      smaller, differently composed set (the same transcendentals plus FINT/\
                      FINTRZ/FSCALE, but no integer ops -- FABS/FNEG/FSQRT stay native, unlike \
                      on the 060) -- instead of taking an \"unimplemented instruction\" \
                      exception, the way real hardware does (that trap is what lets AmigaOS's \
                      68040.library/68060.library install FPSP/ISP software-emulation handlers \
                      at boot; volamos has no equivalent of that persistent, cross-process boot \
                      state, so this flag gets you the same effect for a single run instead). \
                      Only meaningful with --cpu 68040/68060; a no-op for every other --cpu \
                      model. Off by default -- matching real hardware fidelity -- so a \
                      68040-FP-targeted binary traps under --cpu 68040/68060 unless this is \
                      given.\n\n\
                      --fpsp and --fpsp=full emulate all of it. --fpsp=data emulates only the \
                      package's work that depends on the operands: a denormalized or \
                      unnormalized operand, and the overflow and underflow these FPUs trap on \
                      even when disabled in the FPCR. The instructions the CPU lacks, FMOVECR \
                      and packed decimal still trap, so a run catches a compiler that emits \
                      them for -m68040/-m68060 without failing on correct code whose values \
                      need the package."
    )]
    fpsp: Option<Fpsp>,

    /// `--fpsp-emulate`, `--fpsp`'s original name (issue #129): still
    /// accepted, out of `--help`, and noted on stderr by `main`. A flag
    /// of its own rather than a clap alias so the two spellings stay
    /// distinguishable after parsing, and so a conflict error names the
    /// spelling the user actually typed.
    #[arg(long = "fpsp-emulate", action = ArgAction::SetTrue, hide = true)]
    fpsp_emulate_old_spelling: bool,

    /// Batch-execute guest code via the trace JIT (default: no JIT)
    #[arg(
        long = "jit",
        action = ArgAction::SetTrue,
        overrides_with = "no_jit",
        help_heading = "Execution",
        long_help = "Batch-execute guest code via the m68k crate's trace JIT instead of \
                      stepping one instruction at a time (default: no JIT -- the interpreter is \
                      this runtime's correctness reference); every library-call trap boundary \
                      is identical either way."
    )]
    jit: bool,

    /// Step the interpreter one instruction at a time (default)
    #[arg(
        long = "no-jit",
        action = ArgAction::SetTrue,
        overrides_with = "jit",
        help_heading = "Execution"
    )]
    no_jit: bool,

    /// Report timer.device's ReadEClock as emulated time at N MHz (off by default)
    #[arg(
        long = "clock-mhz",
        value_name = "N",
        value_parser = parse_clock_mhz,
        help_heading = "Execution",
        long_help = "Report timer.device's ReadEClock as emulated time derived from the CPU's \
                      own emulated cycle count at N MHz (fractional values allowed, e.g. 25 or \
                      7.14), instead of host wall-clock time -- for reproducible, \
                      host-load-independent A/B benchmarking. Off by default. Cannot be \
                      combined with an explicit --jit (run_batch's trace JIT never tracks a \
                      cycle count, so there'd be nothing to derive emulated time from) or with \
                      --sanitize (the cycle-counted execution path skips the sanitizer's \
                      per-instruction hooks entirely, so its checks would be silently \
                      incomplete rather than merely slow). This is the slowest execution mode: \
                      measured ~2.2x slower than --no-jit and ~7x slower than --jit (CoreMark \
                      1.0 on --cpu 68020, host wall-clock throughput). volamos's memory bus has \
                      no wait states at all, so memory-bound guest code still won't match real \
                      hardware timing, and time spent inside volamos's own native-Rust library \
                      handlers (e.g. CopyMem) or single-stepped guest callbacks (RawDoFmt's \
                      PutChProc, Supervisor's routine) costs zero emulated cycles and is \
                      invisible in the reported total -- the exit report's native-calls \
                      line itemizes that unbilled work (handler call counts, CopyMem \
                      bytes) so it's at least visible."
    )]
    clock_mhz: Option<f64>,

    /// Model a direct-mapped instruction cache sized by --cpu, for more realistic --clock-mhz timings (off by default)
    #[arg(
        long = "cache",
        action = ArgAction::SetTrue,
        help_heading = "Execution",
        long_help = "Model a direct-mapped instruction cache sized by --cpu (256 bytes on \
                      68020/68030, 4096 bytes on 68040/68060 -- 68000/68010 have no on-chip \
                      cache on real hardware, so this is a no-op there), so a loop larger than \
                      the cache -- or extra code size from -Os vs -O2, block duplication, etc. \
                      -- shows up in --clock-mhz timings instead of every instruction fetch \
                      being treated as a free cache hit (issue #148). Flushed by \
                      CacheClearU/CacheClearE, matching real AmigaOS's own cache-coherency \
                      convention for self-modifying code and freshly loaded code. Off by \
                      default so existing --clock-mhz numbers stay comparable across runs \
                      (opt in, as issue #148 asked); meaningless without --clock-mhz, since \
                      that's the only execution path that reports a cycle count for a modeled \
                      cache hit/miss to affect. On --cpu 68040 it changes timing only together \
                      with --mem-wait: the m68k crate's 68040 model assumes every fetch hits, \
                      so the only way a miss costs anything is the line-fill figure --mem-wait \
                      supplies (without it --cache there changes nothing besides \
                      CacheClearU/CacheClearE bookkeeping; issue #158). \
                      Models instruction fetches only: data-cache and memory-latency modeling \
                      live behind --mem-wait."
    )]
    cache: bool,

    /// Model a data cache and memory latency, as PRESET (a3640/zorro3/chip/b1260/bfg9060) or clocks READ[,WRITE] (off by default; needs --clock-mhz)
    #[arg(
        long = "mem-wait",
        value_name = "SPEC",
        value_parser = parse_mem_wait,
        help_heading = "Execution",
        long_help = "Model a data cache and memory latency in --clock-mhz timings, so code \
                      whose working set doesn't fit -- or data in slower memory -- costs what \
                      it costs on real hardware instead of being free (issue #148). SPEC is \
                      either a preset measured on a real A4000 with a 25 MHz A3640 by \
                      Copperline's accelprobe -- a3640 (motherboard RAM: 1304 ns per read \
                      line fill, 368 ns per write), zorro3 (2132/524) or chip (3416/856) --, or the \
                      RAM on a real 68060 card -- b1260 (15.8 clocks per read line fill, 12.75 per \
                      line write-back) or bfg9060 (13.15/9.1, but its write is a single store, so \
                      write-backs come out too cheap) --, or \
                      your own costs as READ or READ,WRITE (e.g. 32.6,9.2 clocks, or 1304ns,368ns \
                      in nanoseconds). A preset for memory on a bus is a time, so it is converted to \
                      clocks at --clock-mhz (at 25 MHz: 32.6 and 9.2 clocks for a3640), while a \
                      card's own RAM keeps its clocks at any speed; your own numbers \
                      are clocks, or nanoseconds with an ns suffix, which convert the same way. \
                      Classes of RAM that differ are costed after it as CLASS=COST (CLASS chip, \
                      slow, fast, accel or z3; COST a read figure or READ/WRITE, clocks or with \
                      an ns suffix nanoseconds; fast, accel and z3 also take a line-fill preset), \
                      e.g. a3640,z3=zorro3,chip=1130ns. Chip and slow RAM are cache-inhibited on \
                      real hardware, so a cost given for them is per access and goes round the \
                      data cache; chip also takes a per-access preset (a4000-030-chip, b1260-chip, or \
                      a3640-chip-est, whose read is an estimate), and the line-fill presets are \
                      refused for both. The data cache models \
                      each part's real organization: 256 bytes direct-mapped and write-through \
                      on the 68030, 4 KiB 4-way copyback on the 68040, 8 KiB 4-way copyback on \
                      the 68060, and none at all on the 68000/68010/68020, where every data \
                      read is a bus access as on the real part. 16-byte lines, with \
                      pseudo-random replacement on the 68040 (the 68060's is not documented, \
                      and is modeled the same way), flushed by CacheClearU/CacheClearE \
                      alongside --cache's instruction cache. Stores follow the part: \
                      write-through bills every store, while \
                      copyback (what 68040.library configures for fast RAM, so what programs \
                      actually run under) bills nothing for a store that hits, allocates the \
                      line on one that misses, and pays once when a dirty line is evicted. \
                      Reads are \
                      charged per line fill, not per access -- the preset numbers were measured \
                      with a 16-byte stride, so charging them per access would overcharge \
                      sequential code about fourfold. Instruction-fetch misses are charged only on \
                      --cpu 68040, and only when --cache is also given (see --cache). Off by \
                      default so existing --clock-mhz numbers stay comparable, and an error \
                      without --clock-mhz, which is the only path that keeps a cycle count."
    )]
    mem_wait: Option<MemWaitSpec>,

    /// Enable shadow-memory checking of guest accesses (off by default)
    #[arg(
        long = "sanitize",
        action = ArgAction::SetTrue,
        help_heading = "Instrumentation",
        long_help = "Enable shadow-memory checking of guest accesses (heap redzones, freed \
                      blocks, below-stack-pointer reads/writes); reports violations to stderr \
                      after the run and then exits with status 99 instead of the program's \
                      own. Off by default; forces --no-jit regardless of \
                      --jit/--no-jit, since the JIT's fast memory path would otherwise bypass \
                      every check."
    )]
    sanitize: bool,

    /// Additionally report reads of uninitialized memory. Implies --sanitize
    #[arg(
        long = "sanitize-uninit",
        action = ArgAction::SetTrue,
        help_heading = "Instrumentation",
        long_help = "Additionally report reads of memory that was allocated but never written. \
                      Implies --sanitize. Separate and off by default because \
                      uninitialized-read detection is the noisiest class in any sanitizer -- a \
                      whole-struct copy that includes padding, or a table scan touching unused \
                      slots, can report legitimately."
    )]
    sanitize_uninit: bool,

    /// Additionally report NULL-pointer and low-memory accesses. Implies --sanitize
    #[arg(
        long = "sanitize-lowmem",
        action = ArgAction::SetTrue,
        help_heading = "Instrumentation",
        long_help = "Additionally report guest data accesses into low memory (addresses 0 to \
                      0x1FF, the exception vector table), the usual destination of a NULL \
                      pointer, the way Enforcer does. Reading the AbsExecBase longword at address 4, supervisor \
                      code and the CPU's own vector fetches are not reported. Implies \
                      --sanitize."
    )]
    sanitize_lowmem: bool,

    /// Additionally report wild-pointer accesses to unmapped addresses. Implies --sanitize
    #[arg(
        long = "sanitize-wild",
        action = ArgAction::SetTrue,
        help_heading = "Instrumentation",
        long_help = "Additionally report guest data accesses to addresses no memory backs: a \
                      garbage pointer, a loop that ran off the end of RAM, or a program poking \
                      hardware registers (custom chips, CIAs, the Kickstart ROM) that volamos \
                      doesn't model. The access still behaves as before (reads give 0, writes \
                      are dropped); this only reports it. Implies --sanitize."
    )]
    sanitize_wild: bool,

    /// Suppress sanitizer violations reported at guest PC ADDR (repeatable)
    #[arg(
        long = "sanitize-ignore-pc",
        value_name = "ADDR",
        value_parser = parse_ignore_pc_arg,
        help_heading = "Instrumentation",
        long_help = "Suppress violations reported at guest PC ADDR (decimal, or hex with a 0x \
                      prefix). Repeatable. For silencing a site you have already triaged, \
                      without needing a suppression file."
    )]
    sanitize_ignore_pc: Vec<u32>,

    /// Fill uncleared allocations with a poison byte instead of zero
    #[arg(
        long = "dirty-heap",
        action = ArgAction::SetTrue,
        help_heading = "Instrumentation",
        long_help = "Fill every AllocMem/AllocVec/AllocPooled block made without MEMF_CLEAR \
                      with 0xA5 instead of leaving it zeroed, so a guest relying on uncleared \
                      memory being zero fails here the way it can on real hardware (where \
                      AllocMem returns whatever debris was there). Independent of --sanitize: \
                      this one changes what the guest sees, rather than just observing it."
    )]
    dirty_heap: bool,

    /// Enable UAE's debug facilities (sprintf port 0xBFFF00, uaelib log trap 0xF0FF60); output goes to stderr (off by default)
    #[arg(
        long = "uae-debug",
        action = ArgAction::SetTrue,
        help_heading = "Instrumentation",
        long_help = "Enable UAE's \"debug sprintf\" port at 0xBFFF00 (WinUAE/amiberry's \
                      debug_mem feature): the guest formats text with plain stores -- a store \
                      at +0 pushes an argument, a long store at +4 of a format-string pointer \
                      prints it, a long store at +8 of a pointer to a va_list-style block \
                      switches arguments to memory -- and the text is written to stderr \
                      exactly as formatted. Integers are 16-bit unless the directive has an \
                      `l`. Works whatever --ram is, and the 12 bytes are kept out of the \
                      guest heap. The same flag also enables UAE's uaelib debug-log trap: \
                      a C-style call to address 0xF0FF60, `calltrap(86, \"message\")` (as \
                      declared in amiberry's uae_pragmas.h), writes `DBG: message` to stderr \
                      and returns 1 (0 for a bad pointer). Needs --ram of 16M or more (a \
                      warning is printed otherwise; the sprintf port still works). Other \
                      uaelib modes return 0 with a one-time warning each. Off by default \
                      and CLI-only (not settable via ~/.volamos/.volamos); forces --no-jit \
                      regardless of --jit/--no-jit, since the JIT's fast memory path would \
                      bypass the sprintf port. Stores to the port are never --sanitize \
                      violations."
    )]
    uae_debug: bool,

    /// Enable Emu68's debug byte port at 0xDEADBEEF; bytes go to stderr (off by default)
    #[arg(
        long = "emu68-debug",
        action = ArgAction::SetTrue,
        help_heading = "Instrumentation",
        long_help = "Enable Emu68's (PiStorm JIT) debug byte port: a byte-sized store to the \
                      absolute address 0xDEADBEEF writes that character to stderr, raw, with \
                      no newline or prefix added. Word and long stores there are not special. \
                      The address is fixed. Only works on 32-bit-addressing CPUs (--cpu 68020 \
                      or later): on the default 68000 and on 68010 the CPU masks the address \
                      to 24 bits, so the port never triggers (a warning is printed). Off by \
                      default and CLI-only (not settable via ~/.volamos/.volamos); forces \
                      --no-jit regardless of --jit/--no-jit. Combinable with --uae-debug. \
                      Stores to the port are never --sanitize violations."
    )]
    emu68_debug: bool,

    /// Report each stack region's high-water-mark usage at exit (off by default)
    #[arg(
        long = "stack-report",
        action = ArgAction::SetTrue,
        help_heading = "Instrumentation",
        long_help = "Track the lowest A7 ever reached on each distinct stack region the guest \
                      runs on, and print bytes-used-of-total for each at exit. A guest that \
                      StackSwaps onto a second stack gets a separate line for it, since usage \
                      on one stack says nothing about the other. Checked at the same \
                      trap-dispatch-boundary granularity as the stack-overflow check: a tight \
                      loop that recurses deep without ever making a library call won't have its \
                      true deepest point observed until its next trap, if any -- so this can \
                      under-report, never over-report, how close a run came to overflowing. \
                      Off by default and CLI-only (not settable via ~/.volamos/.volamos), since \
                      this is diagnostic instrumentation like --sanitize, not something a \
                      stale config file should silently keep turning on."
    )]
    stack_report: bool,

    /// Play the program's audio through the host's audio device (AHI programs, through
    /// the built-in `volamos.audio` driver)
    #[arg(
        long = "audio",
        help_heading = "Audio",
        long_help = "Makes the built-in AHI audio driver, `volamos.audio`, available and plays \
                      its output through the host's default audio device, in real time, \
                      resampled to the device's rate. With --audio-wav as well, the same audio \
                      also goes to the file. Needs a volamos built with the `host-audio` \
                      feature (cargo build --features host-audio; Linux needs the ALSA \
                      development files). Cannot be combined with --clock-mhz: a device plays \
                      in real time and emulated time does not. At exit volamos reports any \
                      underruns (the device wanted audio the program had not produced) and \
                      overruns. Only the top-level program has audio. CLI-only. See the CLI \
                      reference."
    )]
    audio: bool,

    /// Play the program's audio into a WAV file (AHI programs, through the built-in
    /// `volamos.audio` driver)
    #[arg(
        long = "audio-wav",
        value_name = "FILE",
        help_heading = "Audio",
        long_help = "Makes a built-in AHI audio driver, `volamos.audio`, available and plays \
                      its output into FILE as 16-bit stereo PCM at the rate AHI chose (the \
                      driver offers one mode, `DEVS:AudioModes/VOLAMOS`, which appears there \
                      without installing anything). A program that opens \
                      `DEVS:AHI/volamos.audio` (ARI's server with OUTPUT=ahi:0x490001, or \
                      `ahi.device` once a mode is chosen) plays into the file. Combined with \
                      --clock-mhz the file is the same on every run: the driver's passes \
                      are paced by emulated time. Only the top-level program has audio, not \
                      programs it starts with System() or Execute(). CLI-only. See the CLI \
                      reference."
    )]
    audio_wav: Option<PathBuf>,

    /// Write the program's audio as stem files into DIR: master.wav and one source-N.wav per
    /// start of the audio driver
    #[arg(
        long = "audio-stems",
        value_name = "DIR",
        help_heading = "Audio",
        long_help = "Like --audio-wav, but writes into DIR (created if needed) `master.wav`, \
                      everything the built-in `volamos.audio` driver played, and one \
                      `source-N.wav` (N from 1) for each time the driver was started, as \
                      Copperline writes stems. Every file is as long as the master and \
                      time-aligned with it, a source's silent wherever the master holds \
                      another source's audio, so the sources sum to the master. A source is \
                      a start of the driver, not a channel: `ahi.device` mixes a program's \
                      channels before the driver sees them. Can be combined with --audio \
                      and --audio-wav. CLI-only. See the CLI reference."
    )]
    audio_stems: Option<PathBuf>,

    /// Write a machine-readable report of the run to FILE at exit (JSON)
    #[arg(
        long = "report-json",
        value_name = "FILE",
        help_heading = "Instrumentation",
        long_help = "Write one JSON document to FILE when the run ends, alongside the usual \
                      text output on stderr: how it ended (the guest's exit status, volamos's \
                      own and why), the sanitizer's findings with a count per detector, \
                      --stack-report's usage, --clock-mhz's cycles and cache and native-call \
                      totals, and the configuration the run used. The file is also written \
                      when the run fails, and when the process is ended by a signal or by \
                      --timeout on a guest blocked in a host call, though a run ended that way \
                      has only the outcome and the configuration. Only the top-level program is \
                      reported, not programs it starts with System() or Execute(). CLI-only. \
                      See the CLI reference for the format."
    )]
    report_json: Option<PathBuf>,

    /// Write a profile of the run to FILE (callgrind format)
    #[arg(
        long = "profile",
        value_name = "FILE",
        help_heading = "Instrumentation",
        long_help = "Write a profile of the run to FILE, in the callgrind format that \
                      kcachegrind, qcachegrind and callgrind_annotate read: instructions \
                      executed (and cycles, with --clock-mhz) per function and source line, \
                      self and inclusive, and the call graph. A table of the heaviest functions \
                      is printed to stderr too. Functions are named by the program's symbols, \
                      and lines by its LINE debug info; a binary with neither is profiled by \
                      hunk and offset. Time inside library handlers is not counted -- they run \
                      in no emulated time -- but the table lists how many calls each served. \
                      Executes one instruction at a time, as --sanitize does, so it turns the \
                      JIT off if --jit was given; the bookkeeping makes a tight loop take about a quarter longer than a default run. CLI-only."
    )]
    profile: Option<PathBuf>,

    /// Write the source lines the run executed to FILE (lcov)
    #[arg(
        long = "coverage",
        value_name = "FILE",
        help_heading = "Instrumentation",
        long_help = "Write line coverage of the run to FILE, in the lcov .info format: for \
                      every source line the program's LINE debug info names, how many times its \
                      code was entered, with zero for the lines that never ran. A binary \
                      without LINE info (gcc builds carry symbols but not lines) has nothing to \
                      report, and says so. Executes one instruction at a time, as --sanitize \
                      does, so it turns the JIT off if --jit was given; the bookkeeping makes a tight loop take about a quarter longer than a default run. CLI-only."
    )]
    coverage: Option<PathBuf>,

    /// Write the run's samples to FILE, for Geiger's geiger-report (needs --clock-mhz)
    #[arg(
        long = "geiger-profile",
        value_name = "FILE",
        help_heading = "Instrumentation",
        long_help = "Write a profile of the run to FILE in the format of Geiger \
                      (https://github.com/tinic/geiger), a sampling profiler for real Amigas, \
                      so that its host/geiger-report reads it: interactive flame graphs, \
                      source and 68k disassembly, and --diff against a profile taken on a real \
                      machine. volamos takes a sample every clock/rate cycles of emulated \
                      time (see --geiger-rate), the instruction running at that moment, with \
                      the exact call stack, so it needs --clock-mhz for the cycle count. Time \
                      inside library handlers is not sampled -- they run in no emulated time. \
                      Pass the same executable to geiger-report with --exe. Executes one \
                      instruction at a time, as --profile does, so it turns the JIT off if \
                      --jit was given. CLI-only."
    )]
    geiger_profile: Option<PathBuf>,

    /// Samples a second of emulated time for --geiger-profile (default 1000)
    #[arg(
        long = "geiger-rate",
        value_name = "HZ",
        value_parser = clap::value_parser!(u32).range(1..=20000),
        requires = "geiger_profile",
        help_heading = "Instrumentation",
        long_help = "Samples taken a second of emulated time for --geiger-profile, 1 to \
                      20000, default 1000 as Geiger's. A short run needs a higher rate to be \
                      sampled at all, and a loop whose length divides the period can be \
                      sampled at one point of it. Geiger's reader wants the samples closer \
                      together than a 20 ms video frame, so rates under 100 on a long run \
                      confuse its time axis. CLI-only."
    )]
    geiger_rate: Option<u32>,

    /// Wait for gdb on this TCP port before running the program
    #[arg(
        long = "gdbserver",
        value_name = "[ADDR:]PORT",
        value_parser = gdbserver::parse_listen_address,
        help_heading = "Instrumentation",
        long_help = "Serve the GDB remote protocol on TCP [ADDR:]PORT and wait for a debugger \
                      before the program's first instruction (`target remote :PORT` in \
                      m68k-amigaos-gdb). ADDR defaults to 127.0.0.1; port 0 picks a free port. \
                      Detach resumes the run; kill ends it. Runs the interpreter while \
                      attached. Incompatible with --timeout. Not settable from a config file."
    )]
    gdbserver: Option<std::net::SocketAddr>,

    /// With --gdbserver: start the program at once; gdb may attach later
    #[arg(
        long = "gdbserver-nowait",
        action = ArgAction::SetTrue,
        requires = "gdbserver",
        help_heading = "Instrumentation",
        long_help = "With --gdbserver, start the program without waiting for a debugger. gdb \
                      may attach while it runs, which stops it. A run that fails waits for \
                      gdb instead of exiting. Not settable from a config file."
    )]
    gdbserver_nowait: bool,

    /// Enable bsdsocket.library: the host's network, or with =loopback only its loopback interface
    #[arg(
        long = "net",
        value_name = "MODE",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "host",
        value_enum,
        help_heading = "Networking",
        long_help = "Enable bsdsocket.library: real host network access for the guest \
                      (socket/connect/send/recv/... via real host sockets). Off by default and \
                      CLI-only -- not settable via ~/.volamos/.volamos.\n\n\
                      --net and --net=host reach the host's network. --net=loopback reaches only \
                      the host's loopback interface, as a TCP/IP stack with no network interface \
                      but its loopback: binding to INADDR_ANY binds to 127.0.0.1, an address off \
                      127.0.0.0/8 fails with EADDRNOTAVAIL as a local address and ENETUNREACH \
                      as a destination, and names resolve with no name server, from a host table \
                      that has only localhost and loopback. For tests that must not reach the \
                      network."
    )]
    net: Option<Net>,

    /// Read this config file instead of ./.volamos, <program-dir>/.volamos and ~/.volamos
    #[arg(
        long = "config",
        value_name = "FILE",
        value_hint = ValueHint::FilePath,
        conflicts_with = "no_config",
        help_heading = "Configuration",
        long_help = "Read FILE as the only config file, instead of the usual ./.volamos, \
                      <program-dir>/.volamos and ~/.volamos. Unlike those, it must exist. \
                      Relative paths in it resolve against its own directory, and flags on \
                      this command line still win over it."
    )]
    config: Option<PathBuf>,

    /// Read no config file at all
    #[arg(
        long = "no-config",
        action = ArgAction::SetTrue,
        help_heading = "Configuration",
        long_help = "Read no config file at all: neither ./.volamos, <program-dir>/.volamos \
                      nor ~/.volamos. Only this command line and the built-in defaults apply, \
                      which makes a run reproducible on another machine."
    )]
    no_config: bool,

    /// Print a completion script for SHELL and exit
    #[arg(
        long = "completions",
        value_name = "SHELL",
        exclusive = true,
        help_heading = "Shell integration",
        long_help = "Print a completion script for SHELL (bash, elvish, fish, powershell or \
                      zsh) to standard output and exit. No <program> is needed."
    )]
    completions: Option<clap_complete::Shell>,

    /// Print the volamos(1) man page and exit
    #[arg(
        long = "man-page",
        action = ArgAction::SetTrue,
        exclusive = true,
        help_heading = "Shell integration",
        long_help = "Print the volamos(1) man page, in roff, to standard output and exit. No \
                      <program> is needed."
    )]
    man_page: bool,

    /// Print version information and exit
    #[arg(long = "version", action = ArgAction::Version)]
    version: Option<bool>,

    /// The AmigaOS hunk executable to run
    ///
    /// Required, except with `--completions` or `--man-page`: clap skips
    /// the required check when an `exclusive` flag is given, so this is
    /// an `Option` that `main` unwraps once those have been handled.
    #[arg(value_name = "program", required = true, value_hint = ValueHint::FilePath)]
    program: Option<String>,

    /// Arguments passed verbatim to the guest program's own command line
    ///
    /// Everything after `<program>`, including tokens that look like flags
    /// (e.g. `volamos prog -v`), is passed through untouched -- this is
    /// NOT re-parsed by volamos's own flag parser.
    #[arg(
        trailing_var_arg = true,
        allow_hyphen_values = true,
        value_hint = ValueHint::AnyPath
    )]
    guest_args: Vec<String>,
}

/// The `-X`/`--long` spellings of every value-taking flag in [`Cli`],
/// derived from clap's own metadata so [`split_program_boundary`] can
/// never drift out of sync with the flag declarations: a value-taking
/// flag's next token must be consumed as its value rather than mistaken
/// for `<program>` (e.g. `-V SYS:/host/sys prog` -- `/host/sys`'s half
/// of the `-V` value must not end the scan). Positionals have no flag
/// spelling and zero-arity flags (`SetTrue`, `Help`, `Version`) take no
/// value, so neither appears here; nor does a flag whose value only comes
/// after `=` (`--net[=MODE]`, `--fpsp[=WHAT]`), since the next token is
/// never its value. Computed once per process.
fn value_flag_spellings() -> &'static [String] {
    use clap::CommandFactory;
    static SPELLINGS: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    SPELLINGS.get_or_init(|| {
        let cmd = Cli::command();
        let mut out = Vec::new();
        for arg in cmd.get_arguments() {
            if !arg.get_action().takes_values() || arg.is_require_equals_set() {
                continue;
            }
            if let Some(short) = arg.get_short() {
                out.push(format!("-{short}"));
            }
            if let Some(long) = arg.get_long() {
                out.push(format!("--{long}"));
            }
        }
        out
    })
}

/// The letters of the value-taking short flags in [`Cli`] (`V`, `a`), from
/// [`value_flag_spellings`]. Computed once per process.
fn value_short_letters() -> &'static [char] {
    static LETTERS: std::sync::OnceLock<Vec<char>> = std::sync::OnceLock::new();
    LETTERS.get_or_init(|| {
        value_flag_spellings()
            .iter()
            .filter_map(|s| {
                let s = s.strip_prefix('-')?;
                (!s.starts_with('-') && s.chars().count() == 1).then(|| s.chars().next())?
            })
            .collect()
    })
}

/// For a grouped short-flag token (`-vV`, `-sa`, `-vVFOO:/tmp`): clap
/// reads the cluster left to right, and the first flag that takes a
/// value ends it -- the rest of the token is that value (`-VFOO:/tmp`),
/// or, if it is the token's last character, the *next* token is
/// (`-vV FOO:/tmp`). `Some(true)` means the next token is a value,
/// `Some(false)` that the cluster is complete, `None` that `arg` isn't a
/// short cluster at all (a plain `-V`, a long flag, a program name).
/// Without this, `-vV FOO:/tmp prog` took `FOO:/tmp` for `<program>`
/// and clap then reported the real `<program>` missing (issue #363).
fn short_cluster_takes_next_token(arg: &str) -> Option<bool> {
    let rest = arg.strip_prefix('-')?;
    if rest.starts_with('-') || rest.chars().count() < 2 {
        return None;
    }
    let value_shorts = value_short_letters();
    let mut chars = rest.chars().peekable();
    while let Some(c) = chars.next() {
        if value_shorts.contains(&c) {
            return Some(chars.peek().is_none());
        }
    }
    Some(false)
}

/// Splits `args` at the `<program>` boundary (requirement -- see the
/// crate's module doc): the first token that isn't a recognized flag (or
/// a value already consumed by one) ends option parsing; everything after
/// it, however flag-like it looks, is the guest program's own argv,
/// verbatim.
///
/// This is *not* something clap's `trailing_var_arg` achieves on its own:
/// empirically (clap 4.6), `trailing_var_arg` only stops an *unrecognized*
/// token from erroring once the variadic positional starts consuming --
/// it still happily matches a flag clap *does* know about (e.g. `--stack`)
/// anywhere in the whole argument list, not just before `<program>`. So
/// this function does the split by hand first: the returned
/// `before_and_program` half (ending in `<program>` itself) is all clap
/// ever sees; `guest_args` is set on the parsed [`Cli`] afterward by hand
/// (see [`parse_args_raw`] and `main`) rather than ever being handed to
/// clap at all.
///
/// A standalone `--` is clap's own "everything after this is positional"
/// escape -- and clap's unknown-flag error message actively recommends it
/// (`to pass '--foo' as a value, use '-- --foo'`) -- so the scan honors
/// it: the token right after `--` is `<program>` (however flag-like it
/// looks, which is the point of the escape), and everything after *that*
/// is the guest's argv.
///
/// A token starting with `-` that isn't `--` and doesn't take a value is
/// left in the "before" half rather than treated as the boundary -- whether
/// it's a valid zero-arity flag (`-v`, `--sanitize`, ...) or genuinely
/// unknown, clap is the authority on that, and letting it reach clap is
/// exactly what makes an unrecognized `--flag` before `<program>` a clean
/// error (see this crate's module doc on that intentional behavior
/// change from the old hand-rolled parser, which silently treated it as
/// `<program>` instead).
fn split_program_boundary(args: impl Iterator<Item = String>) -> (Vec<String>, Vec<String>) {
    let mut before = Vec::new();
    let mut iter = args;
    while let Some(arg) = iter.next() {
        if arg == "--" {
            // clap's explicit end-of-options escape: the next token is
            // <program> no matter what it looks like. `--` itself still
            // goes to clap so its own positional handling agrees.
            before.push(arg);
            if let Some(program) = iter.next() {
                before.push(program);
                return (before, iter.collect());
            }
            return (before, Vec::new());
        }
        if value_flag_spellings().contains(&arg) {
            before.push(arg);
            if let Some(value) = iter.next() {
                before.push(value);
            }
            continue;
        }
        if let Some(takes_next) = short_cluster_takes_next_token(&arg) {
            before.push(arg);
            if takes_next && let Some(value) = iter.next() {
                before.push(value);
            }
            continue;
        }
        if arg.starts_with('-') {
            before.push(arg);
            continue;
        }
        // First non-flag token (and not a value already consumed above):
        // this is <program>. Everything remaining is the guest's own
        // argv, untouched.
        before.push(arg);
        return (before, iter.collect());
    }
    (before, Vec::new())
}

/// The host exit status for a guest return code. D0 is a full 32-bit
/// register but a process status is one byte: the low byte, like a real
/// shell -- except that a non-zero code whose low byte is zero (256, 512)
/// must not read as success, so it becomes 255 (issue #363).
fn host_exit_code(code: i32) -> i32 {
    match code & 0xFF {
        0 if code != 0 => 255,
        low => low,
    }
}

/// Thin wrapper so [`parse_cpu_type`] fits clap's `fn(&str) -> Result<T, E>`
/// `value_parser` shape (clap's blanket impl already matches this exact
/// signature, so this could be used directly, but a dedicated name keeps
/// `#[arg(value_parser = ...)]` call sites reading the same as every other
/// flag here).
fn parse_cpu_type_arg(s: &str) -> Result<CpuType, String> {
    parse_cpu_type(s)
}

/// Converts a successfully-parsed [`Cli`] into [`parse_args_raw`]'s return
/// contract -- see that function's doc for why `<program>`/`[args...]`
/// travel separately from [`config::Overrides`].
fn cli_to_raw(cli: Cli) -> RawParsedArgs {
    // Bool pairs: whichever of the two flags was actually given last wins
    // (clap's `overrides_with` on both sides of each pair clears the
    // other), matching the old hand-rolled parser's "later flag wins"
    // behavior. Neither given at all leaves the setting unset (`None`),
    // same as every other optional field here.
    let fpu = if cli.fpu {
        Some(true)
    } else if cli.no_fpu {
        Some(false)
    } else {
        None
    };
    let jit = if cli.jit {
        Some(true)
    } else if cli.no_jit {
        Some(false)
    } else {
        None
    };
    let standard_volumes = if cli.defaults {
        Some(true)
    } else if cli.no_defaults {
        Some(false)
    } else {
        None
    };

    let overrides = config::Overrides {
        verbose: cli.verbose.then_some(true),
        snoop: cli.snoop.then_some(true),
        volumes: cli.volume,
        disks: cli.disk,
        assigns: cli.assign,
        vars: cli.var,
        read_only: cli.read_only,
        no_sidecars: cli.no_sidecars,
        path: cli.path,
        timeout: cli.timeout,
        max_instructions: cli.max_instructions,
        date: cli.date,
        date_advance: cli.date_advance.then_some(true),
        cwd: cli.cwd,
        auto_assign_root: cli.auto_assign,
        stack_size: cli.stack,
        ram_size: cli.ram,
        chip_size: cli.chip,
        fast_size: cli.fast,
        slow_size: cli.slow,
        accel_size: cli.accel,
        z3_size: cli.z3,
        cpu_type: cli.cpu,
        fpu,
        jit,
        term_escapes: cli.term_escapes,
        term_charset: cli.term_charset,
        keys: cli.key,
        net: cli.net,
        standard_volumes,
        volumes_dir: cli.volumes_dir,
        ..Default::default()
    };

    // --sanitize-uninit implies --sanitize: asking for uninitialized-read
    // reporting without the shadow map installed could only be a mistake.
    let (sanitize_enabled, sanitize_uninit) = if cli.sanitize_uninit {
        (true, true)
    } else {
        (cli.sanitize, false)
    };
    // The same goes for the two access detectors.
    let sanitize_enabled = sanitize_enabled || cli.sanitize_lowmem || cli.sanitize_wild;
    let sanitize = InstrumentationOptions {
        enabled: sanitize_enabled,
        uninit: sanitize_uninit,
        lowmem: cli.sanitize_lowmem,
        wild: cli.sanitize_wild,
        ignore_pcs: cli.sanitize_ignore_pc,
        dirty_heap: cli.dirty_heap,
        uae_debug: cli.uae_debug,
        emu68_debug: cli.emu68_debug,
    };

    (
        overrides,
        sanitize,
        cli.clock_mhz,
        cli.cache,
        cli.mem_wait,
        // an explicit --fpsp= wins over the old spelling, which means full
        cli.fpsp.unwrap_or(if cli.fpsp_emulate_old_spelling {
            Fpsp::Full
        } else {
            Fpsp::default()
        }),
        cli.stack_report,
        LibraryFlags {
            libs_dir: cli.libs_dir,
            cpu_library: cli.cpu_library,
        },
        cli.program
            .expect("clap requires <program> unless --completions/--man-page ended the run"),
        cli.guest_args,
    )
}

/// Parses a `SIZE` value shared by `--stack` and `--ram`: a plain
/// non-negative byte count, or the same followed by a single `K`/`k`
/// (KiB, `* 1024`) or `M`/`m` (MiB, `* 1024 * 1024`) suffix -- e.g.
/// `"65536"`, `"64K"`, `"1M"`. Rejects empty input, non-digit content
/// before the optional suffix, more than one suffix character, and
/// multiplications that would overflow `u32` (a guest address space is
/// at most 4 GiB, so an overflowing request is never satisfiable
/// anyway). `flag` names the flag in the error message (`"--stack"` or
/// `"--ram"`).
fn parse_byte_size(flag: &str, s: &str) -> Result<u32, String> {
    let (digits, multiplier) = match s.as_bytes().last() {
        Some(b'K') | Some(b'k') => (&s[..s.len() - 1], 1024u32),
        Some(b'M') | Some(b'm') => (&s[..s.len() - 1], 1024 * 1024u32),
        _ => (s, 1u32),
    };
    let value: u32 = digits
        .parse()
        .map_err(|_| format!("{flag} expects a byte count (optionally K/M-suffixed), got {s:?}"))?;
    value
        .checked_mul(multiplier)
        .ok_or_else(|| format!("{flag} value {s:?} overflows"))
}

/// An upper bound `--clock-mhz` refuses outright (issue #102, see
/// [`parse_clock_mhz`]). Exists purely to turn a fat-fingered entry (an
/// extra digit, a misplaced decimal point) into a clear error instead of
/// a silently-nonsensical "the CPU runs at a terahertz" benchmark run --
/// real classic-Amiga hardware, up to and including the fastest
/// Vampire-class FPGA accelerators on the market, never gets remotely
/// close to even a tenth of this.
const MAX_CLOCK_MHZ: f64 = 10_000.0;

/// A lower bound `--clock-mhz` refuses outright, for the same reason
/// [`MAX_CLOCK_MHZ`] exists but at the other end of the scale: without
/// one, something like `--clock-mhz 1e-30` parses as a perfectly
/// ordinary positive, finite `f64` and sails straight through the
/// `is_finite() && > 0.0` check, but drives every `ReadEClock` tick
/// count (`cycles / clock_hz * ECLOCK_PAL_HZ`, see
/// `read_eclock_handler`) to `f64::INFINITY`, which then saturates on
/// the `as u64` cast to `u64::MAX` -- harmless (no panic, no UB), but a
/// benchmark silently reporting the largest possible tick count instead
/// of a clear rejection is exactly the kind of "looks fine, isn't"
/// result `--clock-mhz` exists to avoid. `1 Hz` is generously below any
/// clock rate a real or realistically-slowed-down classic Amiga could
/// plausibly model (even a 1980s calculator's clock beats it), while
/// staying far away from the zero/underflow edge this guards against.
const MIN_CLOCK_MHZ: f64 = 0.000_001;

/// Parses a `--clock-mhz N` value: a positive clock rate in megahertz
/// for `ReadEClock`'s cycle-derived emulated-time mode (issue #102, see
/// [`volamos_core::backend::M68kCpu::set_clock_mhz`]). Fractional values
/// are accepted (`N.parse::<f64>()`) rather than requiring a whole
/// number -- Copperline, this project's own hardware-timing oracle,
/// models an A600's 68000 as `clock_mhz = 25.0`, and a real accelerator
/// board's rated speed is routinely a fraction (e.g. "14.28 MHz" for an
/// early NTSC-derived clock doubler), so an integer-only parser would
/// force a caller to round away the exact rate they're trying to model.
///
/// Rejects empty/non-numeric input, `0` and negative values (there is no
/// such thing as a non-positive clock rate), `NaN`/`inf`/`-inf` (which
/// `f64::parse` otherwise happily accepts and which would poison every
/// downstream division in `Cpu::run_via_cycles`/`read_eclock_handler`),
/// and anything outside [`MIN_CLOCK_MHZ`]..=[`MAX_CLOCK_MHZ`].
fn parse_clock_mhz(s: &str) -> Result<f64, String> {
    let value: f64 = s
        .parse()
        .map_err(|_| format!("--clock-mhz expects a positive number of MHz, got {s:?}"))?;
    if !value.is_finite() || value <= 0.0 {
        return Err(format!(
            "--clock-mhz expects a positive number of MHz, got {s:?}"
        ));
    }
    if value < MIN_CLOCK_MHZ {
        return Err(format!(
            "--clock-mhz {value} is implausibly low (under {MIN_CLOCK_MHZ} MHz) -- check for a \
             typo"
        ));
    }
    if value > MAX_CLOCK_MHZ {
        return Err(format!(
            "--clock-mhz {value} is implausibly high (over {MAX_CLOCK_MHZ} MHz) -- check for a \
             typo"
        ));
    }
    Ok(value)
}

/// Parses a `--cpu MODEL` value (case-insensitive) into a [`CpuType`].
/// Covers every real model the `m68k` crate models -- see
/// [`Cli`] for the accepted spellings.
fn parse_cpu_type(s: &str) -> Result<CpuType, String> {
    match s.to_ascii_lowercase().as_str() {
        "68000" => Ok(CpuType::M68000),
        "68010" => Ok(CpuType::M68010),
        "68020" => Ok(CpuType::M68020),
        "68ec020" => Ok(CpuType::M68EC020),
        "68030" => Ok(CpuType::M68030),
        "68ec030" => Ok(CpuType::M68EC030),
        "68040" => Ok(CpuType::M68040),
        "68ec040" => Ok(CpuType::M68EC040),
        "68lc040" => Ok(CpuType::M68LC040),
        "68060" => Ok(CpuType::M68060),
        "scc68070" => Ok(CpuType::SCC68070),
        _ => Err(format!(
            "--cpu expects one of 68000, 68010, 68020, 68ec020, 68030, 68ec030, 68040, \
             68ec040, 68lc040, 68060, scc68070, got {s:?}"
        )),
    }
}

/// The `--cpu MODEL` spelling for `cpu_type` -- the inverse of
/// [`parse_cpu_type`], so a diagnostic can name the model the way the
/// user wrote it rather than as a Rust enum variant.
fn cpu_model_name(cpu_type: CpuType) -> &'static str {
    match cpu_type {
        CpuType::M68000 => "68000",
        CpuType::M68010 => "68010",
        CpuType::M68020 => "68020",
        CpuType::M68EC020 => "68ec020",
        CpuType::M68030 => "68030",
        CpuType::M68EC030 => "68ec030",
        CpuType::M68040 => "68040",
        CpuType::M68EC040 => "68ec040",
        CpuType::M68LC040 => "68lc040",
        CpuType::M68060 => "68060",
        CpuType::SCC68070 => "scc68070",
        // `CpuType` is the `m68k` crate's, so it can grow a variant (or
        // hand back its `Invalid` sentinel) without this match knowing.
        other => {
            debug_assert!(false, "unnamed CpuType {other:?}");
            "CPU"
        }
    }
}

/// One `--mem-wait` preset: a machine's measured memory costs, for one
/// read line fill and one write.
///
/// The A4000 numbers come from Copperline's `timing-test/
/// accelprobe.asm` run on a real A4000 with a 25 MHz A3640 (cited in
/// issue #148) or a BFG9060, measured with a 16-byte stride so each read is one
/// full line fill -- which is why they are billed per line, not per
/// access (see `FlatMemory::enable_mem_timing`). They describe *that*
/// machine; `R[,W]` is there for any other.
///
/// The `b1260` ones are from `tools/memprobe` on a real A1200 (issue #581).
///
/// Most are times, not clocks (issue #579): motherboard, Zorro III and
/// chip RAM are bus-bound, so a line costs the same time whatever the
/// CPU's clock is, and the clocks the model charges are worked out at
/// `--clock-mhz`. At the board's 25 MHz that gives the figures the
/// probe's clock counts were taken from. RAM on the CPU card itself is
/// synchronous with the CPU, so the presets for it (`b1260`, `bfg9060`)
/// are in clocks instead, and cost the same at any `--clock-mhz`.
struct MemWaitPreset {
    name: &'static str,
    /// What the read figure is the cost of: one cache line fill, or (for
    /// the presets meant for `chip=` and `slow=`) one access.
    per: MemWaitPer,
    read: MemWaitAmount,
    write: MemWaitAmount,
    what: &'static str,
}

/// What a [`MemWaitPreset`]'s figures are the cost of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MemWaitPer {
    /// A 16-byte line fill and a write, through the data cache: the cost
    /// of all memory, or of `fast=`, `accel=` and `z3=`.
    Line,
    /// One bus access, for a cache-inhibited class: `chip=` and `slow=`.
    Access,
}

/// The clock the `a3640` presets were measured at, which is what turns
/// their clock counts into the nanoseconds below.
const MEM_WAIT_PRESET_MHZ: f64 = 25.0;

/// The named `--mem-wait` presets, in the order `--help` lists them.
/// 1304 ns is 32.6 clocks at 25 MHz, and so on down the table.
const MEM_WAIT_PRESETS: &[MemWaitPreset] = &[
    MemWaitPreset {
        name: "a3640",
        per: MemWaitPer::Line,
        read: MemWaitAmount::Nanos(1304.0),
        write: MemWaitAmount::Nanos(368.0),
        what: "A4000 motherboard RAM through a 25 MHz A3640",
    },
    MemWaitPreset {
        name: "zorro3",
        per: MemWaitPer::Line,
        read: MemWaitAmount::Nanos(2132.0),
        write: MemWaitAmount::Nanos(524.0),
        what: "Zorro III RAM on the same machine",
    },
    MemWaitPreset {
        name: "chip",
        per: MemWaitPer::Line,
        read: MemWaitAmount::Nanos(3416.0),
        write: MemWaitAmount::Nanos(856.0),
        what: "chip RAM through the same card",
    },
    // RAM on a 68060 card (issue #581), in clocks: nanoseconds measured at
    // 50 MHz. The B1260's (316 and 255 ns) were taken under 68060.library,
    // so its write is a copyback line's write-back, which is what the model
    // charges for. The BFG9060's (263 and 182 ns) were taken with the MMU
    // off, so its write is one write-through store.
    MemWaitPreset {
        name: "b1260",
        per: MemWaitPer::Line,
        read: MemWaitAmount::Clocks(15.8),
        write: MemWaitAmount::Clocks(12.75),
        what: "RAM on a 50 MHz 68060 Blizzard 1260 in an A1200",
    },
    MemWaitPreset {
        name: "bfg9060",
        per: MemWaitPer::Line,
        read: MemWaitAmount::Clocks(13.15),
        write: MemWaitAmount::Clocks(9.1),
        what: "RAM on a 50 MHz 68060 BFG9060 in an A4000; its write is one store, not a line \
               write-back",
    },
    // The per-access presets (issue #581). Chip RAM is cache-inhibited, so
    // what a program pays is one bus access, which is not the line fill
    // above. See userdocs/Memory-Timing.md for where each figure is from.
    // Chip RAM only: slow RAM (the trapdoor expansion) is behind Gary on
    // a different bus, and nothing has been measured for it.
    MemWaitPreset {
        name: "a4000-030-chip",
        per: MemWaitPer::Access,
        read: MemWaitAmount::Nanos(1134.0),
        write: MemWaitAmount::Nanos(568.0),
        what: "chip RAM, one longword access, from a 25 MHz 68030 board in an A4000 (measured)",
    },
    MemWaitPreset {
        name: "b1260-chip",
        per: MemWaitPer::Access,
        read: MemWaitAmount::Nanos(855.0),
        write: MemWaitAmount::Nanos(680.0),
        what: "chip RAM, one longword access, from a 50 MHz 68060 Blizzard 1260 in an A1200 \
               (measured)",
    },
    MemWaitPreset {
        name: "a3640-chip-est",
        per: MemWaitPer::Access,
        read: MemWaitAmount::Nanos(1422.0),
        write: MemWaitAmount::Nanos(856.0),
        what: "chip RAM, one longword access, through a 68040/68060 card's bridge in an A4000 \
               (write measured, read an ESTIMATE)",
    },
];

/// One `--mem-wait` cost, in the unit it was given in: CPU clocks (a bare
/// number, or the preset for a CPU card's own RAM; used as given) or
/// nanoseconds (a number with an `ns` suffix, or the preset for memory on a
/// bus), which become clocks once `--clock-mhz` is known.
#[derive(Clone, Copy, Debug, PartialEq)]
enum MemWaitAmount {
    Clocks(f64),
    Nanos(f64),
}

impl MemWaitAmount {
    fn in_clocks(self, mhz: f64) -> f64 {
        match self {
            MemWaitAmount::Clocks(clocks) => clocks,
            MemWaitAmount::Nanos(ns) => ns * mhz / 1000.0,
        }
    }
}

impl std::fmt::Display for MemWaitAmount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MemWaitAmount::Clocks(clocks) => write!(f, "{clocks} clocks"),
            MemWaitAmount::Nanos(ns) => write!(f, "{ns} ns"),
        }
    }
}

/// A read cost and a write cost.
#[derive(Clone, Copy, Debug, PartialEq)]
struct MemWaitCostSpec {
    read: MemWaitAmount,
    write: MemWaitAmount,
}

impl MemWaitCostSpec {
    fn clocks(read: f64, write: f64) -> Self {
        Self {
            read: MemWaitAmount::Clocks(read),
            write: MemWaitAmount::Clocks(write),
        }
    }

    fn in_clocks(self, mhz: f64) -> MemWaitCosts {
        MemWaitCosts {
            read_line_clocks: self.read.in_clocks(mhz),
            write_clocks: self.write.in_clocks(mhz),
        }
    }
}

/// What `--mem-wait` was given: the cost of all memory, and the classes
/// of RAM that were given a cost of their own (issue #580).
#[derive(Clone, Debug, PartialEq)]
struct MemWaitSpec {
    base: MemWaitCostSpec,
    regions: Vec<(RegionKind, MemWaitCostSpec)>,
}

impl MemWaitSpec {
    /// The model in CPU clocks at `clock_mhz`.
    ///
    /// Without a clock a time can't be converted, but that run is an
    /// error anyway (`check_mem_wait_clock_mhz`), so the presets' own
    /// clock stands in rather than every caller carrying an `Option`.
    fn in_clocks(&self, clock_mhz: Option<f64>) -> MemWaitModel {
        let mhz = clock_mhz.unwrap_or(MEM_WAIT_PRESET_MHZ);
        let mut model = MemWaitModel::uniform(self.base.in_clocks(mhz));
        for &(kind, spec) in &self.regions {
            model = model.with_region(
                kind,
                RegionCost {
                    costs: spec.in_clocks(mhz),
                    cached: mem_wait_region_is_cached(kind),
                },
            );
        }
        model
    }
}

/// Whether the data cache holds `kind` of RAM. Chip and slow RAM are
/// cache-inhibited on real hardware (the custom chips write them by
/// DMA), so a cost given for them is per access, not per line.
fn mem_wait_region_is_cached(kind: RegionKind) -> bool {
    !matches!(kind, RegionKind::Chip | RegionKind::Slow)
}

/// The classes `--mem-wait` can cost, by the names `--chip`, `--fast`,
/// `--slow`, `--accel` and `--z3` use for their sizes.
const MEM_WAIT_REGIONS: [RegionKind; 5] = [
    RegionKind::Chip,
    RegionKind::Slow,
    RegionKind::Fast,
    RegionKind::Accelerator,
    RegionKind::Zorro3,
];

/// Parses `--mem-wait`: the cost of all memory, then any classes of RAM
/// with a cost of their own, comma-separated.
///
/// - The cost of all memory is a preset name from [`MEM_WAIT_PRESETS`]
///   (a time is converted at `--clock-mhz` by [`MemWaitSpec::in_clocks`]),
///   or `READ` (writes cost the same) or `READ,WRITE`, each in clocks or,
///   with an `ns` suffix, nanoseconds. It can be left out, when
///   everything not given a class costs nothing.
/// - A class is `CLASS=COST`, with `CLASS` one of `chip`, `slow`, `fast`,
///   `accel` or `z3`, and `COST` a read figure, or `READ/WRITE`, each
///   clocks or (with an `ns` suffix) nanoseconds. For `fast`, `accel` and
///   `z3` it can also be a preset name, and the costs are per line, as
///   the cost of all memory is. For `chip` and `slow`, which are
///   cache-inhibited, they are per access, so only a per-access preset
///   ([`MemWaitPer::Access`]) will do: a line fill is not what an access
///   to them costs. Each kind of preset is refused where the other goes.
///
/// Rejects negatives and non-finite values -- a negative charge would
/// run the cycle counter backwards -- and accepts `0` so
/// `--mem-wait 0` can express "model the data cache but charge nothing
/// for a miss", which isolates the cache's hit-rate reporting from its
/// timing effect.
fn parse_mem_wait(raw: &str) -> Result<MemWaitSpec, String> {
    let presets = || {
        MEM_WAIT_PRESETS
            .iter()
            .map(|p| {
                format!(
                    "{} ({}, {} read / {} write)",
                    p.name, p.what, p.read, p.write
                )
            })
            .collect::<Vec<_>>()
            .join("; ")
    };
    // The names of the presets of one kind, for the errors that point at them.
    let names = |per: MemWaitPer| {
        MEM_WAIT_PRESETS
            .iter()
            .filter(|p| p.per == per)
            .map(|p| p.name)
            .collect::<Vec<_>>()
            .join(", ")
    };
    let amount = |text: &str, allow_ns: bool, what: &str| -> Result<MemWaitAmount, String> {
        let text = text.trim();
        let (number, nanos) = match text.strip_suffix("ns") {
            Some(number) if allow_ns => (number.trim(), true),
            _ => (text, false),
        };
        let value: f64 = number.parse().map_err(|_| {
            // Name every preset *and* what it measures: a bad value is
            // most often a misremembered preset, and "a3640" alone
            // doesn't tell anyone whether it's the one they want.
            format!(
                "invalid --mem-wait value '{raw}': expected clocks as READ or READ,WRITE \
                 (e.g. 32.6,9.2), nanoseconds with an ns suffix (e.g. 1304ns,368ns), or one \
                 of these presets (those in ns are converted to clocks at --clock-mhz): {}",
                presets()
            )
        })?;
        if !value.is_finite() || value < 0.0 {
            return Err(format!(
                "invalid --mem-wait {what} '{text}': must be a finite, non-negative number of clocks{}",
                if allow_ns {
                    " (or nanoseconds, with an ns suffix)"
                } else {
                    ""
                }
            ));
        }
        Ok(if nanos {
            MemWaitAmount::Nanos(value)
        } else {
            MemWaitAmount::Clocks(value)
        })
    };
    let preset_spec = |name: &str| {
        MEM_WAIT_PRESETS.iter().find(|p| p.name == name).map(|p| {
            (
                p.per,
                MemWaitCostSpec {
                    read: p.read,
                    write: p.write,
                },
            )
        })
    };

    let tokens: Vec<&str> = raw.split(',').map(str::trim).collect();
    let split = tokens
        .iter()
        .position(|t| t.contains('='))
        .unwrap_or(tokens.len());
    let (base_tokens, class_tokens) = tokens.split_at(split);

    let base = match base_tokens {
        [] => MemWaitCostSpec::clocks(0.0, 0.0),
        [one] => match preset_spec(one) {
            Some((MemWaitPer::Line, preset)) => preset,
            Some((MemWaitPer::Access, _)) => {
                return Err(format!(
                    "--mem-wait {one}: that preset is the cost of one chip or slow RAM access, \
                     not of all memory -- give it to a class, after the cost of the rest: COST,chip={one}"
                ));
            }
            None => {
                let value = amount(one, true, "read cost")?;
                MemWaitCostSpec {
                    read: value,
                    write: value,
                }
            }
        },
        [read, write] => MemWaitCostSpec {
            read: amount(read, true, "read cost")?,
            write: amount(write, true, "write cost")?,
        },
        _ => {
            return Err(format!(
                "invalid --mem-wait value '{raw}': expected a preset, READ or READ,WRITE, \
                 then CLASS=COST for any classes of RAM that differ (e.g. a3640,chip=1130ns)"
            ));
        }
    };

    let mut regions: Vec<(RegionKind, MemWaitCostSpec)> = Vec::new();
    for token in class_tokens {
        let Some((class, cost)) = token.split_once('=') else {
            return Err(format!(
                "invalid --mem-wait value '{raw}': '{token}' follows a CLASS=COST and is not one \
                 (the cost of all memory comes first)"
            ));
        };
        let class = class.trim();
        let kind = MEM_WAIT_REGIONS
            .into_iter()
            .find(|k| k.name() == class)
            .ok_or_else(|| {
                let names: Vec<_> = MEM_WAIT_REGIONS.iter().map(|k| k.name()).collect();
                format!(
                    "invalid --mem-wait class '{class}': expected one of {}",
                    names.join(", ")
                )
            })?;
        if regions.iter().any(|&(seen, _)| seen == kind) {
            return Err(format!("--mem-wait gives {class} a cost twice"));
        }
        let cost = cost.trim();
        let spec = if let Some((per, preset)) = preset_spec(cost) {
            match (mem_wait_region_is_cached(kind), per) {
                (false, MemWaitPer::Access) if kind != RegionKind::Chip => {
                    return Err(format!(
                        "--mem-wait {class}={cost}: that preset is a chip RAM figure, and \
                         nothing has been measured for {class} RAM (it sits behind a different \
                         bus), so give the figure itself, e.g. {class}=1134ns"
                    ));
                }
                (false, MemWaitPer::Line) => {
                    return Err(format!(
                        "--mem-wait {class}={cost}: that preset is a cost per cache line fill, \
                         and {class} RAM is cache-inhibited, so what it costs is per access -- \
                         use a per-access preset ({}) or give the figure itself, e.g. \
                         {class}=1130ns or {class}=28/28",
                        names(MemWaitPer::Access)
                    ));
                }
                (true, MemWaitPer::Access) => {
                    return Err(format!(
                        "--mem-wait {class}={cost}: that preset is the cost of one chip or slow \
                         RAM access, and {class} RAM is cached, so its cost is per line fill -- \
                         use a line-fill preset ({}) or give the figures yourself",
                        names(MemWaitPer::Line)
                    ));
                }
                _ => preset,
            }
        } else {
            let (read, write) = match cost.split_once('/') {
                Some((read, write)) => (read, Some(write)),
                None => (cost, None),
            };
            let read = amount(read, true, "read cost")?;
            let write = match write {
                Some(write) => amount(write, true, "write cost")?,
                None => read,
            };
            MemWaitCostSpec { read, write }
        };
        regions.push((kind, spec));
    }
    Ok(MemWaitSpec { base, regions })
}

/// `--mem-wait`'s modeled data-cache organization for `cpu_type`:
/// size, associativity, and store policy, each the real part's.
///
/// | part | data cache | ways | stores |
/// | --- | --- | --- | --- |
/// | 68000/68010/68020 | none | -- | straight to the bus |
/// | 68030 | 256 B | 1 (direct-mapped) | write-through |
/// | 68040 | 4 KiB | 4 (64 sets) | copyback |
/// | 68060 | 8 KiB | 4 (128 sets) | copyback |
///
/// Three of those columns were learned the expensive way, by codewiz
/// benchmarking #286's first version against Benchwork:
///
/// - **Size** decides whether a working set fits, which is the whole
///   question `--mem-wait` answers, so the 68060 gets its real 8 KiB
///   rather than #148's proposed 4 (which would report thrashing where
///   silicon holds the data).
/// - **Associativity** decides how much of the answer is noise. Two
///   GCC builds of Dhrystone with identical read and write counts
///   differed 50% in line fills under a direct-mapped model, purely
///   from aliasing the real 4-way part would absorb -- 4.5% of
///   runtime, bigger than most compiler effects.
/// - **Store policy** decides whether store-heavy code is billed at
///   all. `68040.library` runs fast RAM copyback on both later parts
///   (hence every C2P routine's mandatory data-cache flush before the
///   Blitter reads), so stores that hit cost nothing on the bus; the
///   68030 has no copyback mode and really is write-through.
///
/// A `0`-byte cache is a real answer rather than "unmodeled": the
/// 68020 has an instruction cache and no data cache, so every data
/// read on one is a bus access. Unlike [`icache_size_for_cpu`] this
/// never returns `None`.
///
/// Note that `icache_size_for_cpu` still carries #148's proposed 4 KiB
/// for the 68060's (really 8 KiB) instruction cache, and models it
/// direct-mapped with longword lines; its doc owns both as deliberate
/// simplifications, and changing them would move existing `--cache`
/// numbers, so they are tracked in #158 rather than altered here.
fn dcache_geometry_for_cpu(cpu_type: CpuType) -> DcacheGeometry {
    let (bytes, ways, copyback) = match cpu_type {
        CpuType::M68EC030 | CpuType::M68030 => (256, 1, false),
        CpuType::M68EC040 | CpuType::M68LC040 | CpuType::M68040 => (4096, 4, true),
        CpuType::M68060 => (8192, 4, true),
        CpuType::M68000 | CpuType::M68010 | CpuType::M68EC020 | CpuType::M68020 => (0, 1, false),
        // As `icache_size_for_cpu`: `CpuType` is the crate's, so it can
        // grow a variant without this match knowing.
        other => {
            debug_assert!(false, "unnamed CpuType {other:?}");
            (0, 1, false)
        }
    };
    DcacheGeometry {
        bytes,
        ways,
        copyback,
    }
}

/// Rejects `--mem-wait` without `--clock-mhz`, the same way
/// [`check_clock_mhz_jit`] rejects an unusable combination rather than
/// letting it silently do nothing: `--clock-mhz` is the only execution
/// path that accumulates a cycle count, so charged memory clocks would
/// go nowhere.
fn check_mem_wait_clock_mhz(
    mem_wait: Option<MemWaitModel>,
    clock_mhz: Option<f64>,
) -> Result<(), String> {
    if mem_wait.is_none() || clock_mhz.is_some() {
        return Ok(());
    }
    Err(
        "--mem-wait needs --clock-mhz: the modeled memory latency is charged in CPU clocks, and \
         only --clock-mhz's execution path keeps a cycle count to charge them to -- add \
         --clock-mhz N (your machine's CPU clock) to use --mem-wait"
            .to_string(),
    )
}

/// `--cache` with `--mem-wait` on a 68040 family part: bills each
/// instruction-cache line fill, through the `m68k` crate's
/// `instruction_fetch_stall_cycles` hook (issue #158; crate side
/// benchmarking m68k-rs#234/#248). Replaces the plain `--cache` model
/// for these parts with the real geometry -- the MC68040 User's Manual's
/// 4 KiB, four-way set-associative, 16-byte-line instruction cache --
/// because pricing a fill needs a real line, not the 4-byte residency
/// approximation the other models use. A no-op for every other part
/// (the crate's 020/030/060 models take cache residency themselves, and
/// since m68k 0.19 the 020/030 would add a reported stall as bus wait
/// states, which a line-fill cost is not) and
/// without both flags: the fill cost is `--mem-wait`'s read-line figure,
/// so without it there is nothing to charge, and `--cache` stays the
/// residency-only model it was.
fn enable_fetch_stall_for_cpu(
    mem: &mut FlatMemory,
    cpu_type: CpuType,
    cache: bool,
    mem_wait: Option<MemWaitModel>,
) {
    if !cache {
        return;
    }
    let Some(model) = mem_wait else {
        return;
    };
    let read_line_clocks = model.base.read_line_clocks;
    if matches!(
        cpu_type,
        CpuType::M68EC040 | CpuType::M68LC040 | CpuType::M68040
    ) {
        mem.enable_fetch_stall(4096, 16, 4, read_line_clocks);
    }
}

/// `--cache`'s (issue #148) instruction-cache size in bytes for
/// `cpu_type`, or `None` on a CPU with no on-chip instruction cache at
/// all on real hardware (68000/68010, plus the non-Amiga `SCC68070`).
/// 256 bytes on 68020/68030 (including the `EC`/plain `MMU` variants,
/// which share the same on-chip cache), 4096 on 68040/68060 -- see the
/// CLI flag's own doc for why that pairing (and the 68040 size in
/// particular) is a deliberate simplification matching issue #148's
/// own proposal and Copperline's `src/cache.rs` design reference,
/// not a claim about real hardware's actual (set-associative, and for
/// the 68060 larger) cache geometry.
fn icache_size_for_cpu(cpu_type: CpuType) -> Option<u32> {
    match cpu_type {
        CpuType::M68EC020 | CpuType::M68020 | CpuType::M68EC030 | CpuType::M68030 => Some(256),
        CpuType::M68EC040 | CpuType::M68LC040 | CpuType::M68040 | CpuType::M68060 => Some(4096),
        CpuType::M68000 | CpuType::M68010 | CpuType::SCC68070 => None,
        // `CpuType` is the `m68k` crate's, so it can grow a variant (or
        // hand back its `Invalid` sentinel) without this match knowing
        // -- same convention as `cpu_model_name` above.
        other => {
            debug_assert!(false, "unnamed CpuType {other:?}");
            None
        }
    }
}

/// Computes `ExecBase.AttnFlags` (`exec/execbase.h`'s `AFF_68010`/
/// `AFF_68020`/`AFF_68030`/`AFF_68040`/`AFF_68060`, plus `AFF_68881`/
/// `AFF_68882` for a coprocessor FPU or `AFF_FPU40` for the 68040's
/// on-die one) for `cpu_type`/`fpu`, matching what real Kickstart
/// startup code fills in for the machine it's actually running on --
/// see [`StartConfig::attn_flags`]'s doc for why the CLI computes this
/// rather than `Runtime`/`StartConfig` knowing about [`CpuType`]
/// directly. Each model's bit is documented as "also set for" every
/// later model (a real 68040 reports `AFF_68010`/`AFF_68020`/
/// `AFF_68030`/`AFF_68040` together, not just its own bit), so this
/// builds the flags cumulatively. `SCC68070` (a system-on-chip, not a
/// real desktop Amiga CPU) reports `0` -- no documented `AFF_*` bit
/// exists for it. `cpu_library` is `--cpu-library`, which changes what a
/// 68040 or 68060 FPU reports: see the arm for those below.
fn attn_flags_for(cpu_type: CpuType, fpu: bool, cpu_library: bool) -> u16 {
    const AFF_68010: u16 = 1 << 0;
    const AFF_68020: u16 = 1 << 1;
    const AFF_68030: u16 = 1 << 2;
    const AFF_68040: u16 = 1 << 3;
    const AFF_68881: u16 = 1 << 4;
    const AFF_68882: u16 = 1 << 5;
    const AFF_FPU40: u16 = 1 << 6;
    const AFF_68060: u16 = 1 << 7;

    let mut flags = 0u16;
    if matches!(
        cpu_type,
        CpuType::M68010
            | CpuType::M68EC020
            | CpuType::M68020
            | CpuType::M68EC030
            | CpuType::M68030
            | CpuType::M68EC040
            | CpuType::M68LC040
            | CpuType::M68040
            | CpuType::M68060
    ) {
        flags |= AFF_68010;
    }
    if matches!(
        cpu_type,
        CpuType::M68EC020
            | CpuType::M68020
            | CpuType::M68EC030
            | CpuType::M68030
            | CpuType::M68EC040
            | CpuType::M68LC040
            | CpuType::M68040
            | CpuType::M68060
    ) {
        flags |= AFF_68020;
    }
    if matches!(
        cpu_type,
        CpuType::M68EC030
            | CpuType::M68030
            | CpuType::M68EC040
            | CpuType::M68LC040
            | CpuType::M68040
            | CpuType::M68060
    ) {
        flags |= AFF_68030;
    }
    if matches!(
        cpu_type,
        CpuType::M68EC040 | CpuType::M68LC040 | CpuType::M68040 | CpuType::M68060
    ) {
        flags |= AFF_68040;
    }
    if cpu_type == CpuType::M68060 {
        flags |= AFF_68060;
    }

    if fpu {
        match cpu_type {
            // The full M68040/M68060's on-die FPU. `fpu` is the
            // *resolved* value here ([`resolve_cpu_and_fpu`], issues
            // #167/#174): it defaults to `true` for these two models
            // (real hardware always has the FPU), so a plain
            // `--cpu 68040`/`68060` reports it; the only way it's
            // `false` here is an explicit `--cpu 68060 --no-fpu` (the
            // FPU-less 68LC060/68EC060, which genuinely has no FPU to
            // advertise -- `--cpu 68040 --no-fpu` never even reaches
            // this arm, it's substituted to `M68EC040` first).
            //
            // `AFF_68881 | AFF_68882` are set *as well as* `AFF_FPU40`
            // (issue #175): a real 68040/68060 system booted with
            // SetPatch (`68040.library`/`68060.library` loaded) sets
            // all three for compatibility, and programs commonly test
            // `AFF_68881` alone to mean "an FPU is present" --
            // ixemul.library's own init is one of them. Without
            // `--cpu-library`, this runtime starts in the post-SetPatch
            // state, consistent with the FPU
            // transcendentals those libraries would trap-and-emulate
            // being available via `--fpsp` rather than a trap
            // being the only outcome.
            //
            // With `--cpu-library` the run starts before SetPatch
            // instead, with `AFF_FPU40` alone, and the library sets the
            // other two once its handlers are in. AROS's 680x0.library
            // (`arch/m68k-all/m680x0/init.c`) installs no handlers when
            // `AFF_68882` is set already, and none without `AFF_FPU40`.
            // On a 68040 this is what Kickstart 3.1 (40.68) leaves,
            // checked in Copperline. On a 68060, Kickstart 3.1 sets no
            // FPU bit and no `AFF_68060`; this follows a Kickstart that
            // knows the 68060 instead, as AROS's does
            // (`arch/m68k-amiga/boot/start.c`), so that the AROS library
            // works there. A library that leaves the two clear gets a
            // warning after the run (`cpu_library_left_fpu_flags_clear`).
            CpuType::M68040 | CpuType::M68060 if cpu_library => {
                flags |= AFF_FPU40;
            }
            CpuType::M68040 | CpuType::M68060 => {
                flags |= AFF_FPU40 | AFF_68881 | AFF_68882;
            }
            CpuType::M68EC020 | CpuType::M68020 | CpuType::M68EC030 | CpuType::M68030 => {
                flags |= AFF_68881 | AFF_68882;
            }
            _ => {}
        }
    }

    flags
}

/// Splits `NAME:rest` on the *first* `:` -- a volume/assign name can't
/// itself contain `:` (it's the Amiga path syntax's own separator), so
/// this is unambiguous even though the `rest` (a host directory, or an
/// Amiga path target) might rarely contain further `:` characters of
/// its own.
fn split_name_value<'a>(flag: &str, arg: &'a str) -> Result<(&'a str, &'a str), String> {
    match arg.split_once(':') {
        Some((name, rest)) if !name.is_empty() => Ok((name, rest)),
        _ => Err(format!("{flag} expects NAME:VALUE, got {arg:?}")),
    }
}

/// Splits a `--var`/`VAR` value at its first `=`: the name must not be
/// empty, the value may be (and may itself contain `=`).
fn split_var<'a>(flag: &str, arg: &'a str) -> Result<(&'a str, &'a str), String> {
    match arg.split_once('=') {
        Some((name, value)) if !name.is_empty() => Ok((name, value)),
        _ => Err(format!("{flag} expects NAME=VALUE, got {arg:?}")),
    }
}

/// The internal volume `--cpu-library`'s file is reached through: its
/// directory, so the library is opened by a path that cannot collide with
/// a user's own `LIBS:` or other volumes.
const CPU_LIBRARY_VOLUME: &str = "CPULIB";

/// The name `--cpu-library`'s file is opened by: a path through
/// [`CPU_LIBRARY_VOLUME`], which `vfs_config_from_opts` mounts on the file's
/// directory. Checked here so a missing file is one clear error before
/// anything runs.
fn cpu_library_open_name(file: &Path) -> Result<String, String> {
    if !file.is_file() {
        return Err(format!("--cpu-library {}: not a file", file.display()));
    }
    let name = file
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| format!("--cpu-library {}: not a usable file name", file.display()))?;
    Ok(format!("{CPU_LIBRARY_VOLUME}:{name}"))
}

/// [`parse_args_raw`]'s return type, factored out purely to satisfy
/// clippy's `type_complexity` lint -- see that function's doc for what
/// each element means; `Option<f64>` is `--clock-mhz`'s CLI-only value
/// (issue #102), threaded alongside `InstrumentationOptions` for the
/// same reason (see `Options::clock_mhz`'s doc). The first `bool` is
/// `--cache` (issue #148, see `Options::cache`'s doc); the `Fpsp` is
/// `--fpsp` (issue #129, see `Options::fpsp`'s doc); the
/// second `bool` is `--stack-report` (see `Options::stack_report`'s doc) --
/// all CLI-only for the same reason.
type RawParsedArgs = (
    config::Overrides,
    InstrumentationOptions,
    Option<f64>,
    bool,
    Option<MemWaitSpec>,
    Fpsp,
    bool,
    LibraryFlags,
    String,
    Vec<String>,
);

/// The CLI-only flags that bring in real 68k libraries: `--libs-dir` and
/// `--cpu-library`. Both are kept out of `config::Overrides` deliberately
/// -- swapping a native implementation for, or adding, real unvalidated
/// 68k code is not something a stale `~/.volamos` should switch on for
/// every run in a directory -- so they ride through [`resolve`] together.
#[derive(Debug, Default)]
struct LibraryFlags {
    libs_dir: Option<PathBuf>,
    cpu_library: Option<PathBuf>,
}

/// Parses `args` (a command line's tokens, *not* including argv\[0\]) via
/// clap's [`Cli`], returning the raw pieces [`resolve`] needs.
///
/// Returns the *raw* [`config::Overrides`] rather than a fully-resolved
/// [`Options`] -- unlike a config file, `<program>`/`[args...]` aren't
/// part of that shared vocabulary, so they're returned alongside it
/// rather than folded in; and keeping built-in defaults out of this
/// function is what lets `main` tell "explicitly set on the CLI" apart
/// from "left at its default" when merging in `~/.volamos`/`.volamos`
/// (see `crate::config`'s module doc). [`parse_args`] is the
/// no-config-files convenience wrapper most callers (and every existing
/// test) actually want.
///
/// `-h`/`--help` (and clap's auto-added `--version`) are reported as
/// `Err(String::new())`, matching the pre-clap contract: the caller is
/// expected to treat an empty message as "already handled, exit 0"
/// rather than printing it. `main` itself does *not* go through this
/// function for the real binary's own invocation -- see its own doc for
/// why it calls `Cli::try_parse()`/`ClapError::exit()` directly instead,
/// which gets clap's own fully-formatted `--help` output for free rather
/// than discarding it here.
///
/// Only ever called from tests (via [`parse_args`] or directly) in a
/// real build of this crate -- `#[allow(dead_code)]` rather than
/// `#[cfg(test)]` so doc links to it from non-test code (`resolve`'s own
/// doc, `main`'s doc) keep resolving.
#[allow(dead_code)]
fn parse_args_raw(args: impl Iterator<Item = String>) -> Result<RawParsedArgs, String> {
    // See `split_program_boundary`'s doc for why this split has to happen
    // by hand before clap ever sees anything: clap's own `trailing_var_arg`
    // doesn't stop it from matching a *recognized* flag spelling anywhere
    // in the whole argument list, only an unrecognized one.
    let (before, guest_args) = split_program_boundary(args);
    // clap expects argv[0] (the program name) as the first item; our
    // callers' iterators never include it (see `main`, which already
    // consumed it via `args.next()` before calling this).
    let argv = std::iter::once("volamos".to_string()).chain(before);
    match Cli::try_parse_from(argv) {
        // Like --help: output instead of a run, so nothing to return.
        Ok(cli) if cli.completions.is_some() || cli.man_page => Err(String::new()),
        Ok(mut cli) => {
            cli.guest_args = guest_args;
            Ok(cli_to_raw(cli))
        }
        Err(e) => match e.kind() {
            clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion => {
                Err(String::new())
            }
            _ => Err(e.render().to_string()),
        },
    }
}

/// Fills every unset field of `overrides` with its built-in default,
/// producing the final [`Options`] `run` consumes. Used both by
/// [`parse_args`] (CLI-only, no config files) and by `main` (after
/// merging CLI overrides with `~/.volamos`/`.volamos`).
///
/// Applies [`resolve_cpu_and_fpu`]'s issue #167/#174 resolution here,
/// against `overrides.cpu_type`/`overrides.fpu` *before* either is
/// defaulted -- the 68040 substitution must only trigger on an
/// *explicit* `--no-fpu`/`FPU=false` (not on an implicit absent flag),
/// and the 68040/68060 FPU-present-by-default rule needs to see
/// whether the flag was given at all -- and by the time this function
/// would otherwise default `cpu_type`/`fpu` itself, those distinctions
/// no longer exist.
#[allow(clippy::too_many_arguments)] // internal helper; one param per CLI-only setting threaded past config::Overrides
fn resolve(
    overrides: config::Overrides,
    sanitize: InstrumentationOptions,
    clock_mhz: Option<f64>,
    cache: bool,
    mem_wait: Option<MemWaitSpec>,
    fpsp: Fpsp,
    stack_report: bool,
    libraries: LibraryFlags,
    cli_jit: Option<bool>,
    program: String,
    guest_args: Vec<String>,
) -> Result<Options, String> {
    let (cpu_type, fpu, cpu_fpu_substituted) =
        resolve_cpu_and_fpu(overrides.cpu_type, overrides.fpu);
    let layout = resolve_memory_layout(&overrides, cpu_type)?;
    let ram_size = layout.contiguous_prefix().0 as u32;
    let jit = overrides.jit.unwrap_or(false);
    // See JitSource's doc: only matters when `jit` is actually `true`,
    // in which case it's either straight from this command line's own
    // `--jit` (`cli_jit == Some(true)`), or `overrides.jit` only ended
    // up `true` because a config file's `JIT=true` won out over an
    // absent CLI flag (`config::merge`'s CLI-wins-when-present rule
    // means `cli_jit` can only be `Some(false)` or `None` here, never
    // `Some(true)` -- if it were, `overrides.jit` would already equal
    // it).
    let jit_source = if !jit {
        JitSource::Default
    } else if cli_jit == Some(true) {
        JitSource::CommandLine
    } else {
        JitSource::ConfigFile
    };
    let guest_args_os = guest_args.iter().map(Into::into).collect();
    Ok(Options {
        verbose: overrides.verbose.unwrap_or(false),
        snoop: overrides.snoop.unwrap_or(false),
        program,
        guest_args,
        workbench: false,
        shell: false,
        gdbserver: None,
        gdbserver_nowait: false,
        report_json: None,
        audio_wav: None,
        audio_stems: None,
        audio_live: false,
        virtual_files: Default::default(),
        profile: None,
        coverage: None,
        geiger_profile: None,
        geiger_rate: geiger_prof::DEFAULT_RATE,
        volumes: overrides.volumes,
        disks: overrides.disks,
        assigns: overrides.assigns,
        vars: overrides.vars,
        read_only: overrides.read_only,
        no_sidecars: overrides.no_sidecars,
        path: overrides.path,
        timeout: overrides.timeout,
        max_instructions: overrides.max_instructions,
        date: overrides.date,
        date_advance: overrides.date_advance.unwrap_or(false),
        cwd: overrides.cwd,
        auto_assign_root: overrides.auto_assign_root,
        libs_dir: libraries.libs_dir,
        cpu_library: libraries.cpu_library,
        stack_size: overrides.stack_size.unwrap_or(DEFAULT_STACK_SIZE),
        ram_size,
        layout,
        cpu_type,
        cpu_fpu_substituted,
        fpu,
        jit,
        jit_source,
        sanitize,
        clock_mhz,
        cache,
        mem_wait: mem_wait.as_ref().map(|spec| spec.in_clocks(clock_mhz)),
        fpsp,
        stack_report,
        net: overrides.net.unwrap_or_default(),
        term_escapes: overrides.term_escapes.unwrap_or_default(),
        term_charset: overrides.term_charset.unwrap_or_default(),
        keys: overrides.keys,
        guest_args_os,
        // Only ever non-empty when `overrides` already includes
        // `config::built_in_defaults`'s own layer -- `main` merges that
        // in before calling `resolve`; `parse_args` (CLI-only, no
        // config files, no defaults -- see its own doc) never does, so
        // both are always empty there, matching its "just the flags"
        // scope.
        lazy_volumes: overrides.lazy_volumes,
        host_cwd: overrides.standard_volumes.unwrap_or(true),
        ephemeral_dirs: overrides.ephemeral_dirs,
    })
}

/// CLI-only argument parsing, ignoring `~/.volamos`/`.volamos` entirely.
/// `main` doesn't use this directly (it needs [`parse_args_raw`]'s CLI
/// overrides kept separate so it can merge in config-file values before
/// resolving defaults) -- this is the convenience every test in this
/// module wants instead.
#[cfg(test)]
fn parse_args(args: impl Iterator<Item = String>) -> Result<Options, String> {
    let (
        overrides,
        sanitize,
        clock_mhz,
        cache,
        mem_wait,
        fpsp,
        stack_report,
        libraries,
        program,
        guest_args,
    ) = parse_args_raw(args)?;
    let cli_jit = overrides.jit;
    resolve(
        overrides,
        sanitize,
        clock_mhz,
        cache,
        mem_wait,
        fpsp,
        stack_report,
        libraries,
        cli_jit,
        program,
        guest_args,
    )
}

/// Works out the initial guest current directory per the defaulting rule
/// documented in [`Cli`]: an explicit `--cwd` wins; otherwise
/// the first `-V` volume's root, else the first `-a` assign's root,
/// else `"root:"` (meaningful only in combination with `--auto-assign`,
/// which maps the otherwise-unknown `root:` onto `<auto-assign-root>/
/// root` -- if neither is configured, `Vfs::new` reports it as an
/// `UnknownVolume` error, same as any other unresolvable cwd).
fn default_cwd(opts: &Options) -> String {
    if let Some(cwd) = &opts.cwd {
        return cwd.clone();
    }
    if let Some((name, _)) = opts.volumes.first() {
        return format!("{name}:");
    }
    if let Some((name, _)) = opts.assigns.first() {
        return format!("{name}:");
    }
    "root:".to_string()
}

/// The files in a `--libs-dir` directory that stay unused, being libraries
/// that only volamos itself provides
/// ([`volamos_core::dispatch::is_built_in_only_library`]).
fn libs_dir_ignored(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.path().is_file())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| volamos_core::dispatch::is_built_in_only_library(name))
        .collect();
    names.sort();
    names
}

/// Builds the [`VfsConfig`] `opts` describes, or `None` if no VFS-related
/// flag was given at all (see [`Options::wants_vfs`]). `run` builds a
/// [`Vfs`] from this once for the top-level [`Runtime`], and clones it
/// into the `System()`/`Execute` nested-runner closure (see
/// [`run_nested_program`]) so a nested program gets an independently
/// constructed [`Vfs`] from the *same* configuration -- there's no way to
/// reach back into the parent's already-installed `Vfs` from there
/// anyway ([`crate::dispatch::Runtime`] owns it by value, not by any
/// handle a closure built before the `Runtime` exists could hold).
fn vfs_config_from_opts(opts: &Options) -> Option<VfsConfig> {
    // A `--workbench` start needs locks for the directories of the
    // program and its project files, so it needs volumes even with none
    // configured (`--no-defaults`).
    if !opts.wants_vfs() && !opts.workbench {
        return None;
    }
    let mut volumes = opts.volumes.clone();
    if let Some(dir) = &opts.libs_dir {
        // Mounted under a dedicated, internal-only volume name -- see
        // `volamos_core::dispatch::LIBS_DIR_OVERRIDE_VOLUME`'s doc --
        // rather than onto `LIBS:` itself, so a `--libs-dir` override
        // never shadows an ordinary `-V`/`-a`-configured `LIBS:` for
        // anything other than the libraries `Runtime::
        // enable_libs_dir_override`'s own dedicated dispatch tier
        // explicitly checks it for.
        volumes.push((
            volamos_core::dispatch::LIBS_DIR_OVERRIDE_VOLUME.to_string(),
            dir.clone(),
        ));
    }
    if let Some(file) = &opts.cpu_library {
        // The directory the library file is in, under an internal volume
        // of its own, so `prepare_cpu_library` can name the file by path.
        let dir = file
            .parent()
            .filter(|d| !d.as_os_str().is_empty())
            .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
        volumes.push((CPU_LIBRARY_VOLUME.to_string(), dir));
    }
    let mut config = VfsConfig {
        volumes,
        assigns: opts.assigns.clone(),
        auto_assign_root: opts.auto_assign_root.clone(),
        cwd: default_cwd(opts),
        lazy_volumes: opts.lazy_volumes.clone(),
        read_only: opts.read_only.clone(),
        no_sidecars: opts.no_sidecars.clone(),
        virtual_files: opts.virtual_files.clone(),
    };
    // With no `--cwd`, the guest starts where the user is (issue #518): a
    // relative name given to a program means what it does in a shell. The
    // directory is reached through a volume that already covers it, else one
    // of its own (`WORK:`), unless the user has that name.
    let mut started_in_host_dir = false;
    if opts.cwd.is_none()
        && opts.host_cwd
        && let Ok(here) = std::env::current_dir()
    {
        started_in_host_dir = config.start_in_host_dir(
            &here,
            &[
                volamos_core::dispatch::LIBS_DIR_OVERRIDE_VOLUME,
                CPU_LIBRARY_VOLUME,
            ],
        );
    }
    // A directory no volume covers gets one of its own, so the program
    // has a `PROGDIR:` and home directory, and `--workbench` can lock
    // the directories it passes (see `VfsConfig::cover_host_dir`).
    let mut dirs: Vec<PathBuf> = vec![dir_of(Path::new(&opts.program))];
    if opts.workbench {
        dirs.extend(opts.guest_args_os.iter().map(|p| dir_of(Path::new(p))));
    }
    let mut first_added = None;
    for dir in dirs {
        if let Some(name) = config.cover_host_dir(&dir) {
            first_added.get_or_insert(name);
        }
    }
    // With nothing else configured the default cwd (`root:`) would not
    // resolve; start in the first volume made here instead.
    if let Some(name) = first_added
        && !started_in_host_dir
        && opts.cwd.is_none()
        && opts.volumes.is_empty()
        && opts.assigns.is_empty()
        && opts.auto_assign_root.is_none()
    {
        config.cwd = format!("{name}:");
    }
    Some(config)
}

/// The directory containing `file` (`.` for a bare name, which `Path::parent`
/// reports as the empty path).
fn dir_of(file: &Path) -> PathBuf {
    match file.parent() {
        Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

/// The host-side `System()`/`Execute()` runner installed on the
/// top-level [`Runtime`] this CLI builds (see [`volamos_core::dosseg`]'s
/// module docs for the overall architecture): loads `host_path` as a seglist,
/// as `LoadSeg` does and as the top-level program is loaded (issue #680), into a
/// *fresh* guest address space and runs it to
/// completion in a brand-new [`Runtime`], sharing `vfs_config` (the same
/// volumes/assigns the parent run was given) and `stack_size`.
///
/// Output goes to this process's own `std::io::stdout()`, opened fresh
/// here -- not threaded through from whatever `out` sink the *parent*
/// guest program's `Runtime::run` call was given -- since this closure
/// runs from inside a library-call handler with no access to that mid-run
/// borrow; see `volamos_core::dosseg`'s module docs for the consequence
/// this has for tests that capture output into an in-memory buffer.
///
/// **Scope cut**: the nested `Runtime` built here does *not* itself get
/// a `System()`/`Execute` runner installed, so a nested program's own
/// `System()`/`Execute` calls fail cleanly (see
/// [`volamos_core::dosseg::DosState::system`]/`execute`) rather than
/// recursing to a second level -- documented, not silent; revisit if a
/// corpus binary needs `System()`-calling-`System()`.
///
/// Returns the nested program's own exit code, or `-1` if it couldn't be
/// loaded/run at all (unreadable file, not a valid hunk executable, or a
/// [`volamos_core::RuntimeError`] during the nested run) -- `System()`'s
/// own "couldn't run it" sentinel, reused here since a load/run failure
/// deep inside a nested program is, from the parent guest's point of
/// view, indistinguishable from "the command couldn't be invoked".
/// The guest-visible program name for `pr_CLI`'s `cli_CommandName`
/// (`dos.library`'s `GetProgramName()`): the host path's own file name,
/// matching how a real AmigaOS Shell records just the command as typed
/// (not a full path) in `cli_CommandName`. Falls back to the whole path
/// string verbatim if it has no file-name component (e.g. `.` or `/`),
/// which should never happen for an actual loadable program path but
/// costs nothing to handle rather than panic.
fn program_name_from_path(path: &std::path::Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

/// Where a PC in a loaded program, library or device is, as a report says it:
/// `file:line in IMAGE` or `symbol+0xN in IMAGE`, and with no debug info
/// `IMAGE hunk N+0xOFFSET`.
fn format_image_location(at: &volamos_core::dosseg::ImageLocation) -> String {
    match &at.location {
        Some(loc) => format!("{} in {}", format_location(loc), at.image),
        None => format!("{} hunk {}+{:#x}", at.image, at.hunk, at.offset),
    }
}

/// Formats a resolved [`Location`] for a diagnostic message:
/// `"hello.c:42"` for source-line info, `"Do_Law+0x12"` for a symbol.
fn format_location(loc: &Location) -> String {
    match loc {
        Location::Line { file, line } => format!("{file}:{line}"),
        Location::Symbol { name, offset } if *offset == 0 => name.clone(),
        Location::Symbol { name, offset } => format!("{name}+{offset:#x}"),
    }
}

/// Prints a `--sanitize` run's violations to stderr (nothing if there were
/// none), once per top-level or nested run, right after it finishes, so a
/// `System()`/`Execute()`-spawned nested program's own violations are
/// reported too. They are annotated with source
/// locations where the program's debug info (or failing that, its
/// symbol table) can supply them -- see `crate::loader`'s
/// `lookup_location` and issue #74.
///
/// `program` is the parsed executable and `load` where its hunks
/// landed; both are needed because the debug info records
/// *hunk-relative* offsets, so a PC has to have its hunk's load address
/// subtracted before it means anything. Passing `None` (the overlay
/// loading path, which doesn't produce a `LoadResult`) just prints
/// addresses alone, exactly as before.
fn report_sanitizer_violations(
    runtime: &Runtime<M68kCpu>,
    program: Option<(&loader::HunkFile, &loader::LoadResult)>,
) -> bool {
    if let Some(shadow) = runtime.memory().shadow()
        && shadow.violation_count() > 0
    {
        match program {
            Some((file, load)) => eprint!(
                "{}",
                shadow.report_with(|pc| {
                    load.lookup_location(file, pc)
                        .as_ref()
                        .map(format_location)
                        .or_else(|| {
                            runtime
                                .locate_image_pc(pc)
                                .as_ref()
                                .map(format_image_location)
                        })
                })
            ),
            None => eprint!(
                "{}",
                shadow.report_with(|pc| runtime
                    .locate_image_pc(pc)
                    .as_ref()
                    .map(format_image_location))
            ),
        }
        return true;
    }
    false
}

/// Writes `--profile`'s and `--coverage`'s files and prints the profile
/// table, once the run is over (issue #456). `program` is the parsed
/// executable and where it was loaded, for names and lines; a run without
/// it (an overlay executable has no [`loader::LoadResult`]) cannot be
/// resolved, and says so.
fn write_profile_outputs(
    runtime: &mut Runtime<M68kCpu>,
    opts: &Options,
    program: Option<(&loader::HunkFile, &loader::LoadResult)>,
) {
    let library_calls = runtime.library_call_counts();
    let Some(profiler) = runtime.take_profile() else {
        return;
    };
    let Some((file, load)) = program else {
        for (flag, path) in [
            ("--profile", &opts.profile),
            ("--coverage", &opts.coverage),
            ("--geiger-profile", &opts.geiger_profile),
        ] {
            if path.is_some() {
                eprintln!(
                    "volamos: {flag}: an overlay executable is not supported: \
                     its hunks are not all loaded up front"
                );
            }
        }
        return;
    };
    if let Some(path) = &opts.profile {
        let resolver = profile_out::Resolver::new(file, load, profile_out::entries(&profiler));
        profile_out::write(
            "--profile",
            path,
            &profile_out::callgrind(&profiler, &resolver, &opts.program),
        );
        eprint!(
            "{}",
            profile_out::table(&profiler, &resolver, &library_calls)
        );
    }
    if let (Some(path), Some(mhz)) = (&opts.geiger_profile, opts.clock_mhz) {
        let capture = geiger_prof::Capture {
            file,
            load,
            program: &opts.program,
            rate: opts.geiger_rate,
            clock_hz: (mhz * 1_000_000.0) as u64,
            attn_flags: attn_flags_for(opts.cpu_type, opts.fpu, opts.cpu_library.is_some()),
            has_format_word: opts.cpu_type != CpuType::M68000,
        };
        let bytes = geiger_prof::encode(&profiler, &capture);
        if let Err(e) = std::fs::write(path, bytes) {
            eprintln!("volamos: --geiger-profile {}: {e}", path.display());
        } else {
            let taken = profiler.sampled();
            let kept = profiler.samples().len() as u64;
            eprintln!(
                "volamos: --geiger-profile: {kept} samples at {} Hz of emulated time{}",
                opts.geiger_rate,
                if taken > kept {
                    format!(" ({} more taken and not kept)", taken - kept)
                } else {
                    String::new()
                }
            );
            let deepest = profiler.chains().iter().map(Vec::len).max().unwrap_or(0);
            if deepest > geiger_prof::MAX_STACK_DEPTH {
                eprintln!(
                    "volamos: --geiger-profile: calls were {deepest} deep and the format keeps \
                     {}: the outermost callers are missing from the stacks",
                    geiger_prof::MAX_STACK_DEPTH
                );
            }
            if kept == 0 {
                eprintln!(
                    "volamos: --geiger-profile: the run was shorter than one sample; \
                     raise --geiger-rate to see anything in it"
                );
            }
        }
    }
    if let Some(path) = &opts.coverage {
        let text = profile_out::lcov(&profiler, file, load);
        if text.is_empty() {
            eprintln!(
                "volamos: --coverage: {} has no LINE debug info, so there are no source \
                 lines to report",
                opts.program
            );
        }
        profile_out::write("--coverage", path, &text);
    }
}

/// `--report-json`'s `config` section: what the run is using, so a report
/// describes itself (issue #458). The effective values, after the command
/// line, config files and defaults have been merged -- not what was typed.
fn config_json(opts: &Options) -> report::Json {
    use report::Json;
    let regions = opts
        .layout
        .regions()
        .iter()
        .map(|r| {
            Json::object([
                ("kind", Json::str(r.kind.name())),
                ("base", Json::UInt(u64::from(r.base))),
                ("size", Json::UInt(u64::from(r.size))),
            ])
        })
        .collect();
    Json::object([
        ("program", Json::str(opts.program.clone())),
        ("cpu", Json::str(cpu_model_name(opts.cpu_type))),
        ("fpu", Json::Bool(opts.fpu)),
        ("jit", Json::Bool(opts.jit)),
        ("ram_size", Json::UInt(u64::from(opts.ram_size))),
        ("stack_size", Json::UInt(u64::from(opts.stack_size))),
        ("memory_map", Json::Array(regions)),
        ("clock_mhz", Json::opt(opts.clock_mhz, Json::Float)),
        ("cache", Json::Bool(opts.cache)),
        (
            "mem_wait",
            Json::opt(opts.mem_wait, |model| {
                let regions = MEM_WAIT_REGIONS
                    .into_iter()
                    .filter_map(|kind| model.region(kind).map(|cost| (kind, cost)))
                    .map(|(kind, cost)| {
                        (
                            kind.name().to_string(),
                            Json::object([
                                ("read_clocks", Json::Float(cost.costs.read_line_clocks)),
                                ("write_clocks", Json::Float(cost.costs.write_clocks)),
                                ("cached", Json::Bool(cost.cached)),
                            ]),
                        )
                    });
                Json::object([
                    ("read_line_clocks", Json::Float(model.base.read_line_clocks)),
                    ("write_clocks", Json::Float(model.base.write_clocks)),
                    ("regions", Json::Object(regions.collect())),
                ])
            }),
        ),
        (
            "sanitize",
            Json::object([
                ("enabled", Json::Bool(opts.sanitize.enabled)),
                ("uninit", Json::Bool(opts.sanitize.uninit)),
                ("low_memory", Json::Bool(opts.sanitize.lowmem)),
                ("wild", Json::Bool(opts.sanitize.wild)),
            ]),
        ),
        ("stack_report", Json::Bool(opts.stack_report)),
        ("timeout_seconds", Json::opt(opts.timeout, Json::Float)),
        (
            "max_instructions",
            Json::opt(opts.max_instructions, Json::UInt),
        ),
        ("date", Json::opt(opts.date, Json::Int)),
        ("workbench", Json::Bool(opts.workbench)),
        ("shell", Json::Bool(opts.shell)),
        ("gdbserver", Json::Bool(opts.gdbserver.is_some())),
    ])
}

/// `--report-json`'s `sanitizer` section: the violations, each with the
/// source location the debug info or symbols give, and a count per
/// detector -- `low_memory` is `--sanitize-lowmem`'s, `wild`
/// `--sanitize-wild`'s. `null` for a run without `--sanitize`.
///
/// The counts come three ways, over everything (`total`) and per detector
/// (`by_class`): `sites` is distinct PCs, as the text report's "site(s)";
/// `findings` distinct `(pc, address, kind)` records, the entries of
/// `list`; `violations` how often they happened in all.
fn sanitizer_json(
    runtime: &Runtime<M68kCpu>,
    program: Option<(&loader::HunkFile, &loader::LoadResult)>,
) -> report::Json {
    use report::Json;
    use volamos_core::sanitize::{ViolationClass, ViolationKind};
    let Some(shadow) = runtime.memory().shadow() else {
        return Json::Null;
    };
    let violations = shadow.violations();
    // Three counts, from coarse to fine, over any set of violations:
    // distinct PCs (the text report's "site(s)"), distinct
    // `(pc, address, kind)` records, and how often they happened.
    let counts = |of: &mut dyn Iterator<Item = &volamos_core::sanitize::Violation>| {
        let (mut pcs, mut findings, mut hits) = (std::collections::BTreeSet::new(), 0u64, 0u64);
        for v in of {
            pcs.insert(v.pc);
            findings += 1;
            hits += v.hits;
        }
        Json::object([
            ("sites", Json::UInt(pcs.len() as u64)),
            ("findings", Json::UInt(findings)),
            ("violations", Json::UInt(hits)),
        ])
    };
    let by_class = ViolationClass::ALL
        .iter()
        .map(|&class| {
            let counted = counts(&mut violations.iter().filter(|v| v.class() == class));
            (class.name().to_string(), counted)
        })
        .collect();
    let list = violations
        .iter()
        .map(|v| {
            let kind = match v.kind {
                ViolationKind::InvalidRead => "invalid_read",
                ViolationKind::InvalidWrite => "invalid_write",
                ViolationKind::UninitRead => "uninit_read",
                ViolationKind::ReturnAddressCorrupted => "return_address_corrupted",
            };
            let location = program
                .and_then(|(file, load)| load.lookup_location(file, v.pc))
                .map(|loc| format_location(&loc))
                .or_else(|| {
                    runtime
                        .locate_image_pc(v.pc)
                        .as_ref()
                        .map(format_image_location)
                });
            Json::object([
                ("class", Json::str(v.class().name())),
                ("kind", Json::str(kind)),
                ("pc", Json::UInt(u64::from(v.pc))),
                ("location", Json::opt(location, Json::Str)),
                ("address", Json::UInt(u64::from(v.addr))),
                ("size", Json::UInt(u64::from(v.size))),
                ("hits", Json::UInt(v.hits)),
                ("site", Json::opt(v.site, |site| Json::str(site.name()))),
                ("reason", Json::opt(v.reason, |r| Json::str(r.name()))),
            ])
        })
        .collect();
    Json::object([
        (
            "detectors",
            Json::object([
                ("uninit", Json::Bool(shadow.report_uninit)),
                ("low_memory", Json::Bool(shadow.report_low_memory)),
                ("wild", Json::Bool(shadow.report_wild)),
            ]),
        ),
        ("total", counts(&mut violations.iter())),
        // Past `MAX_VIOLATIONS` distinct findings the log stops growing:
        // the counts and `list` hold the logged ones only, and this is how
        // many further violations were seen and dropped.
        ("suppressed", Json::UInt(shadow.suppressed_count())),
        ("by_class", Json::Object(by_class)),
        ("list", Json::Array(list)),
    ])
}

/// What `--report-json` says about a run that died inside the runtime,
/// beyond the diagnostic text (`outcome.detail`): for a call volamos does
/// not implement, which function it was, so a sweep can group failures by
/// function without parsing prose; for an instruction the CPU could not
/// run, where it was and why. `None` for any other failure.
///
/// `candidates` are the library entries the call could have been, as the
/// diagnostic's own guess: one `library`/`function` when the offset names
/// a function in a known library's table, else the bases the address was
/// near, with `function` `null`.
fn failure_detail(
    error: &volamos_core::dispatch::RuntimeError,
    locate: impl Fn(u32) -> Option<String>,
) -> Option<report::Json> {
    use report::Json;
    use volamos_core::dispatch::{DispatchError, RuntimeError};
    match error {
        RuntimeError::Dispatch(DispatchError::UnknownCall {
            pc,
            opcode,
            candidates,
        }) => {
            let candidates = candidates
                .iter()
                .map(|(name, offset)| {
                    let (library, function) = match name.split_once('/') {
                        Some((library, function)) => (library, Some(function)),
                        None => (name.as_str(), None),
                    };
                    Json::object([
                        ("library", Json::str(library)),
                        ("function", Json::opt(function, Json::str)),
                        ("offset", Json::Int(i64::from(*offset))),
                    ])
                })
                .collect();
            Some(Json::object([
                ("failure", Json::str("unimplemented_call")),
                ("pc", Json::UInt(u64::from(*pc))),
                ("location", Json::opt(locate(*pc), Json::Str)),
                ("opcode", Json::UInt(u64::from(*opcode))),
                ("candidates", Json::Array(candidates)),
            ]))
        }
        RuntimeError::UnexpectedStop { reason, pc } => Some(Json::object([
            ("failure", Json::str("unexpected_stop")),
            ("pc", Json::UInt(u64::from(*pc))),
            ("location", Json::opt(locate(*pc), Json::Str)),
            ("reason", Json::str(reason.clone())),
        ])),
        _ => None,
    }
}

/// Whether `--audio` can be honoured with the options given (`--audio-wav` and
/// `--audio-stems` always can).
fn check_audio(opts: &Options) -> Result<(), String> {
    if !opts.audio_live {
        return Ok(());
    }
    if cfg!(not(feature = "host-audio")) {
        return Err(
            "--audio: this volamos was built without host audio (cargo build --features \
             host-audio); --audio-wav FILE plays into a file with any build"
                .to_string(),
        );
    }
    if opts.clock_mhz.is_some() {
        return Err(
            "--audio cannot be combined with --clock-mhz: the audio device plays in real \
             time and --clock-mhz's emulated time does not; use --audio-wav FILE for a \
             reproducible capture"
                .to_string(),
        );
    }
    Ok(())
}

/// The sink `--audio`, `--audio-wav` and `--audio-stems` ask for: the WAV file,
/// the stem files, the host device, or several; `None` for none.
fn make_audio_sink(
    opts: &Options,
) -> Result<Option<Box<dyn volamos_core::audio::AudioSink>>, String> {
    let mut sinks: Vec<Box<dyn volamos_core::audio::AudioSink>> = Vec::new();
    if let Some(path) = &opts.audio_wav {
        let sink = volamos_core::audio::WavSink::create(path)
            .map_err(|e| format!("--audio-wav {}: {e}", path.display()))?;
        sinks.push(Box::new(sink));
    }
    if let Some(dir) = &opts.audio_stems {
        let sink = volamos_core::audio::StemSink::create(dir)
            .map_err(|e| format!("--audio-stems {}: {e}", dir.display()))?;
        sinks.push(Box::new(sink));
    }
    #[cfg(feature = "host-audio")]
    if opts.audio_live {
        sinks.push(Box::new(volamos_core::hostaudio::HostSink::new()));
    }
    Ok(match sinks.len() {
        0 => None,
        1 => sinks.pop(),
        _ => Some(Box::new(volamos_core::audio::TeeSink::new(sinks))),
    })
}

/// Whether any of `--audio`, `--audio-wav` and `--audio-stems` was given.
fn audio_requested(opts: &Options) -> bool {
    opts.audio_wav.is_some() || opts.audio_stems.is_some() || opts.audio_live
}

/// What the audio went to, for the reports: `wav`, `host`, or `wav+host`.
fn audio_sink_name(opts: &Options) -> &'static str {
    let file = opts.audio_wav.is_some() || opts.audio_stems.is_some();
    match (file, opts.audio_live) {
        (true, true) => "wav+host",
        (false, true) => "host",
        (true, false) => "wav",
        (false, false) => "none",
    }
}

/// What `--audio`/`--audio-wav` did, at exit on stderr: where it went, how
/// long the audio was, and anything that went wrong with it.
fn report_audio(opts: &Options, audio: &volamos_core::audio::AudioStats) {
    let mut to = Vec::new();
    if let Some(path) = &opts.audio_wav {
        to.push(path.display().to_string());
    }
    if let Some(dir) = &opts.audio_stems {
        to.push(format!("{}/ (stems)", dir.display()));
    }
    if opts.audio_live {
        to.push("the host audio device".to_string());
    }
    let path = to.join(" and ");
    if audio.passes == 0 && audio.sink_error.is_none() {
        eprintln!("volamos: audio: nothing was played into {path}");
        return;
    }
    let seconds = if audio.rate == 0 {
        0.0
    } else {
        audio.frames as f64 / f64::from(audio.rate)
    };
    eprintln!(
        "volamos: audio: {} passes, {} frames at {} Hz ({seconds:.3} s) into {path}; \
         {} skipped, {} late",
        audio.passes, audio.frames, audio.rate, audio.skipped_passes, audio.late_passes
    );
    if audio.format_errors > 0 {
        eprintln!(
            "volamos: audio: {} pass(es) had a buffer that is not 16-bit mono or stereo, played as silence",
            audio.format_errors
        );
    }
    let sink = &audio.sink;
    if sink.underruns > 0 || sink.overruns > 0 {
        eprintln!(
            "volamos: audio: {} underrun(s) ({} frames of silence played), {} overrun(s) \
             ({} frames dropped)",
            sink.underruns, sink.underrun_frames, sink.overruns, sink.overrun_frames
        );
    }
    if let Some(error) = &audio.sink_error {
        eprintln!("volamos: audio: {path}: {error}");
    }
}

/// `--report-json`'s `audio` section: `null` without `--audio`, `--audio-wav` or `--audio-stems`.
fn audio_json(opts: &Options, audio: &volamos_core::audio::AudioStats) -> report::Json {
    use report::Json;
    if !audio_requested(opts) {
        return Json::Null;
    }
    Json::object([
        ("sink", Json::str(audio_sink_name(opts))),
        (
            "file",
            Json::opt(opts.audio_wav.as_ref(), |p| {
                Json::str(p.display().to_string())
            }),
        ),
        (
            "stems_dir",
            Json::opt(opts.audio_stems.as_ref(), |p| {
                Json::str(p.display().to_string())
            }),
        ),
        ("rate", Json::UInt(u64::from(audio.rate))),
        ("passes", Json::UInt(audio.passes)),
        ("frames", Json::UInt(audio.frames)),
        ("skipped_passes", Json::UInt(audio.skipped_passes)),
        ("late_passes", Json::UInt(audio.late_passes)),
        ("format_errors", Json::UInt(audio.format_errors)),
        ("underruns", Json::UInt(audio.sink.underruns)),
        ("underrun_frames", Json::UInt(audio.sink.underrun_frames)),
        ("overruns", Json::UInt(audio.sink.overruns)),
        ("overrun_frames", Json::UInt(audio.sink.overrun_frames)),
        ("error", Json::opt(audio.sink_error.clone(), Json::str)),
    ])
}

/// `--report-json`'s `stack` section: `--stack-report`'s regions, `null`
/// without the flag and an empty list when no library call was dispatched.
fn stack_json<C: volamos_core::cpu::Cpu + 'static>(runtime: &Runtime<C>) -> report::Json {
    use report::Json;
    let Some(entries) = runtime.stack_usage_report() else {
        return Json::Null;
    };
    Json::Array(
        entries
            .iter()
            .map(|entry| {
                Json::object([
                    ("lower", Json::UInt(u64::from(entry.sp_lower))),
                    ("task", Json::UInt(u64::from(entry.task))),
                    ("bytes_used", Json::UInt(u64::from(entry.bytes_used()))),
                    ("bytes_total", Json::UInt(u64::from(entry.bytes_total()))),
                ])
            })
            .collect(),
    )
}

/// `--report-json`'s `clock` section: what `--clock-mhz` reports, `null`
/// without it. `mem_timing` and `native_calls` are `null` when there was
/// nothing to report, as the text report's lines are left out.
fn clock_json<C: volamos_core::cpu::Cpu + 'static>(runtime: &Runtime<C>) -> report::Json {
    use report::Json;
    let Some((cycles, clock_hz)) = runtime.emulated_cycles() else {
        return Json::Null;
    };
    let work = runtime.emulated_instruction_and_access_counts();
    let mem_timing = runtime.mem_timing_counts().map(|c| {
        Json::object([
            ("data_reads", Json::UInt(c.reads)),
            ("line_fills", Json::UInt(c.fills)),
            ("line_hits", Json::UInt(c.hits)),
            ("writes", Json::UInt(c.writes)),
            ("dirty_line_writebacks", Json::UInt(c.evictions)),
            ("uncached_reads", Json::UInt(c.uncached_reads)),
            ("uncached_writes", Json::UInt(c.uncached_writes)),
        ])
    });
    let native_calls = runtime
        .native_call_counts()
        .map(|(counts, copy_mem_bytes)| {
            Json::object([
                ("total", Json::UInt(counts.iter().map(|(_, n)| n).sum())),
                ("copy_mem_bytes", Json::UInt(copy_mem_bytes)),
                (
                    "by_function",
                    Json::Array(
                        counts
                            .iter()
                            .map(|(name, n)| {
                                Json::object([
                                    ("function", Json::str(name.clone())),
                                    ("calls", Json::UInt(*n)),
                                ])
                            })
                            .collect(),
                    ),
                ),
            ])
        });
    Json::object([
        ("cycles", Json::UInt(cycles)),
        ("clock_hz", Json::Float(clock_hz)),
        ("emulated_seconds", Json::Float(cycles as f64 / clock_hz)),
        ("instructions", Json::opt(work, |(i, _, _)| Json::UInt(i))),
        ("bus_reads", Json::opt(work, |(_, r, _)| Json::UInt(r))),
        ("bus_writes", Json::opt(work, |(_, _, w)| Json::UInt(w))),
        ("mem_timing", Json::opt(mem_timing, |j| j)),
        ("native_calls", Json::opt(native_calls, |j| j)),
    ])
}

/// The exit status of a `--sanitize` run that reported violations, in
/// place of the guest's own: the report alone would let a test harness
/// that only looks at the exit status pass a run that corrupted memory.
/// Distinct from the small codes AmigaOS programs return (5/10/20) and
/// from 1, so a harness can tell the two failures apart.
const SANITIZER_EXIT_CODE: i32 = 99;

/// The exit status of a run that volamos itself could not carry to the
/// guest's own `rts`: the program couldn't be read or didn't parse as a
/// hunk executable, or the run started and then died inside the runtime
/// (an unimplemented library call, an invalid instruction, a stack
/// overflow). Every one of those also prints a `volamos: ...`
/// diagnostic to stderr.
///
/// Distinct from `1` so a harness can tell "volamos failed" from "the
/// guest ran to completion and returned 1", which until now shared a
/// status and forced test programs to avoid returning 1 at all. Like
/// [`SANITIZER_EXIT_CODE`] it sits above the small codes AmigaOS
/// programs return (`RETURN_WARN` 5, `RETURN_ERROR` 10, `RETURN_FAIL`
/// 20), and a guest is still free to return 98 itself -- the status
/// alone can't be a proof, only a strong signal, which is why the
/// stderr diagnostic is the other half of the contract.
const RUNTIME_ERROR_EXIT_CODE: u8 = 98;

/// The exit status when `--timeout` or `--max-instructions` stopped the
/// run (issue #453): next to [`RUNTIME_ERROR_EXIT_CODE`] and
/// [`SANITIZER_EXIT_CODE`], so a harness can tell "took too long" from
/// "crashed" and from "corrupted memory".
const LIMIT_EXIT_CODE: i32 = 97;

/// How often `--timeout`'s watchdog, after raising the stop flag, looks
/// at whether the run has made progress (issue #471); and so how long a
/// single library call has to wait on the host, with the flag raised,
/// before the watchdog ends the process itself: the run ends when two
/// readings of [`volamos_core::cpu::RunLimits::phase`] this far apart
/// find it in host code at the same value (see [`BlockedWatch`]).
///
/// The grace no longer decides the diagnosis. Before #471 the watchdog
/// ended the run as "blocked in a library call" whenever the CPU had not
/// reached a limit check within this long of the flag, which it was
/// assumed to do in "a few milliseconds": a debug build takes about
/// 30 ms per `LIMIT_CHECK_BATCH` (#470), and `--sanitize` runs or a
/// loaded machine can take much longer, so a running guest was being
/// killed with no location. Now a guest that is executing instructions
/// is never ended by the watchdog, however slowly it runs: it stops at
/// its next check and reports where it was. The grace is only the
/// latency of ending a run that really is blocked.
const BLOCKED_GRACE: std::time::Duration = std::time::Duration::from_secs(1);

/// The `--timeout` watchdog's view of whether the guest is blocked in a
/// host call, from readings of [`volamos_core::cpu::RunLimits::phase`]
/// taken once per [`BLOCKED_GRACE`] after the stop flag is raised.
///
/// The phase is odd while a CPU is executing guest instructions, which
/// will reach a limit check and see the flag on their own, and even
/// while the run is in host code. Only a reading that is even *and the
/// same as the previous one* means the same host call has been running
/// for the whole interval: that is a call waiting on the host (console
/// input, a socket, a `Wait()` with nothing to signal), which the flag
/// cannot end, so the watchdog has to. Anything else -- an odd reading,
/// or an even one that moved -- is progress, and the watchdog waits for
/// the next reading; except that an odd reading repeated
/// [`STALLED_READINGS`] times is a CPU that has stopped retiring
/// instructions, and is ended too.
///
/// Host-side work that is not waiting -- a `System()` loading a large
/// child, a huge `Read()` -- looks the same as waiting from here, and
/// is ended as "blocked" if one such call outlasts a grace; that was so
/// before #471 as well, and the message is right in spirit: the time
/// went to the host, not to guest instructions.
#[derive(Debug)]
struct BlockedWatch {
    /// The previous reading of the phase.
    last: u64,
    /// How many readings in a row, the latest included, were `last`.
    repeated: u32,
}

/// How many consecutive readings, one per [`BLOCKED_GRACE`], the
/// `--timeout` watchdog accepts with the run in guest code at the same
/// phase before it gives up waiting for the CPU to see the stop flag
/// ([`Verdict::Stalled`]). A CPU that is executing instructions reaches
/// a limit check within `LIMIT_CHECK_BATCH` of them, which takes tens
/// of milliseconds even in a sanitized debug build, so this many graces
/// without one means the CPU is not retiring instructions at all (a
/// hang in the emulator core, say), and `--timeout` still has to end
/// the process: fail loudly instead of hanging the host. Generous, so
/// that no slow-but-running guest is taken for one.
const STALLED_READINGS: u32 = 30;

/// What one reading of [`volamos_core::cpu::RunLimits::phase`] tells
/// the `--timeout` watchdog (see [`BlockedWatch`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    /// The run has moved since the previous reading, or is in guest code
    /// and will see the stop flag at its next limit check: keep waiting.
    Running,
    /// The run has been in the same host call since the previous
    /// reading: a library call waiting on the host, which the stop flag
    /// cannot end.
    Blocked,
    /// The run has been in guest code at the same phase for
    /// [`STALLED_READINGS`] readings: the CPU is not retiring
    /// instructions.
    Stalled,
}

impl BlockedWatch {
    /// A watch seeded with the reading taken as the stop flag is raised,
    /// so a run blocked at the deadline is ended one grace later, not
    /// two.
    fn new(phase: u64) -> Self {
        Self {
            last: phase,
            repeated: 1,
        }
    }

    /// Records the reading `phase` and says what it means.
    fn read(&mut self, phase: u64) -> Verdict {
        if phase == self.last {
            self.repeated += 1;
        } else {
            self.last = phase;
            self.repeated = 1;
        }
        let in_host = volamos_core::cpu::RunLimits::phase_is_host(phase);
        if in_host && self.repeated >= 2 {
            Verdict::Blocked
        } else if !in_host && self.repeated >= STALLED_READINGS {
            Verdict::Stalled
        } else {
            Verdict::Running
        }
    }
}

/// The [`volamos_core::cpu::RunLimits`] `opts` asks for, and for a
/// `--timeout` the watchdog thread that raises their stop flag. The run
/// is over when the returned sender is dropped, which stops the
/// watchdog. Every `Runtime` of the run, `System()` children included,
/// gets a clone of the limits.
fn run_limits(
    opts: &Options,
) -> (
    volamos_core::cpu::RunLimits,
    Option<std::sync::mpsc::Sender<()>>,
) {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::RecvTimeoutError;
    let stop = opts
        .timeout
        .map(|_| std::sync::Arc::new(AtomicBool::new(false)));
    let limits = volamos_core::cpu::RunLimits {
        max_instructions: opts.max_instructions,
        used: Default::default(),
        stop: stop.clone(),
        ..Default::default()
    };
    let phase = limits.phase.clone();
    let watchdog = opts.timeout.zip(stop).map(|(secs, stop)| {
        let (done, finished) = std::sync::mpsc::channel::<()>();
        let program = opts.program.clone();
        std::thread::Builder::new()
            .name("volamos-timeout".to_string())
            .spawn(move || {
                let deadline = std::time::Duration::from_secs_f64(secs);
                if finished.recv_timeout(deadline) != Err(RecvTimeoutError::Timeout) {
                    return;
                }
                stop.store(true, Ordering::Relaxed);
                // A CPU running guest code sees the flag at its next
                // limit check and the run ends on its own, dropping
                // `done`; the watchdog only has to end a run that stays in
                // one host call for a whole grace (see `BlockedWatch`).
                let mut watch = BlockedWatch::new(phase.load(Ordering::Relaxed));
                loop {
                    if finished.recv_timeout(BLOCKED_GRACE) != Err(RecvTimeoutError::Timeout) {
                        return;
                    }
                    match watch.read(phase.load(Ordering::Relaxed)) {
                        Verdict::Running => {}
                        Verdict::Blocked => {
                            eprintln!(
                                "volamos: {program}: timed out after {secs}s, while blocked in \
                                 a library call waiting on the host"
                            );
                            volamos_core::exectask::exit_now(LIMIT_EXIT_CODE);
                        }
                        Verdict::Stalled => {
                            eprintln!(
                                "volamos: {program}: timed out after {secs}s, and the CPU then \
                                 retired no instructions for {}s",
                                BLOCKED_GRACE.as_secs() * u64::from(STALLED_READINGS)
                            );
                            volamos_core::exectask::exit_now(LIMIT_EXIT_CODE);
                        }
                    }
                }
            })
            .expect("spawn the --timeout watchdog");
        done
    });
    (limits, watchdog)
}

/// The guest's RAM for `layout`, wired to `cpu_type`'s address bus: a
/// 68000/68010 ignores the top byte of every address, and so must the
/// native library handlers that dereference guest pointers on the CPU's
/// behalf (see `FlatMemory::set_address_mask`). Every place that builds
/// guest memory goes through here, so the CPU's mask and the memory's
/// cannot drift apart.
fn new_guest_memory(layout: &volamos_core::memmap::MemoryLayout, cpu_type: CpuType) -> FlatMemory {
    let mut mem = FlatMemory::from_layout(layout);
    mem.set_address_mask(address_mask(cpu_type));
    mem
}

/// Picks the guest memory map from the merged flags/config (issue
/// #332): `--ram` alone keeps its original meaning (one chip + fast
/// range of that total size, [`volamos_core::memmap::MemoryLayout::legacy_exact`]);
/// any of `--chip`/`--fast`/`--slow`/`--accel`/`--z3` start from the
/// `--cpu`'s default sizes and override the named classes; with neither,
/// the CPU default. Mixing `--ram` with a region flag is an error, as
/// is a layout the CPU's address bus cannot reach.
fn resolve_memory_layout(
    overrides: &config::Overrides,
    cpu_type: CpuType,
) -> Result<volamos_core::memmap::MemoryLayout, String> {
    use volamos_core::memmap::{MemoryLayout, RegionSizes};
    let bits = if addressable_bytes(cpu_type) <= (1 << 24) {
        24
    } else {
        32
    };
    let flags = [
        ("--chip", overrides.chip_size),
        ("--fast", overrides.fast_size),
        ("--slow", overrides.slow_size),
        ("--accel", overrides.accel_size),
        ("--z3", overrides.z3_size),
    ];
    let explicit_regions = flags.iter().any(|(_, v)| v.is_some());
    let layout = match (overrides.ram_size, explicit_regions) {
        (Some(_), true) => {
            let named: Vec<&str> = flags
                .iter()
                .filter(|(_, v)| v.is_some())
                .map(|(n, _)| *n)
                .collect();
            return Err(format!(
                "--ram (total RAM) cannot be combined with {}: use --ram alone, or size the \
                 regions individually",
                named.join("/")
            ));
        }
        (Some(ram), false) => {
            check_ram_addressable(ram, cpu_type)?;
            return Ok(MemoryLayout::legacy_exact(ram));
        }
        (None, true) => {
            let d = RegionSizes::for_address_bits(bits);
            let sizes = RegionSizes {
                chip: overrides.chip_size.unwrap_or(d.chip),
                fast: overrides.fast_size.unwrap_or(d.fast),
                slow: overrides.slow_size.unwrap_or(d.slow),
                accel: overrides.accel_size.unwrap_or(d.accel),
                z3: overrides.z3_size.unwrap_or(d.z3),
            };
            let layout = MemoryLayout::from_sizes(sizes)
                .map_err(|e| format!("invalid memory layout: {e}"))?;
            layout
                .check_address_bits(bits)
                .map_err(|e| format!("invalid memory layout: {e} -- ask for a 32-bit address bus with --cpu 68020 (or any later model)"))?;
            return Ok(layout);
        }
        (None, false) => MemoryLayout::default_for_address_bits(bits),
    };
    Ok(layout)
}

/// Checks that `ram_size` is an address space the configured CPU can
/// actually reach (issue #98).
///
/// The guest stack lives at the top of the address space, so a `--ram`
/// larger than the CPU's address bus can express puts `A7` at an
/// address that wraps: the `JSR` into a library pushes its return
/// address into low memory instead, and the `RTS` pops whatever was
/// there. That is what real hardware does, and it manifests as the
/// baffling "continuation stub trapped at 0x000000c4 with no pending
/// continuation" several calls into a run rather than as a complaint
/// about the flags -- so, like an oversized `--stack` (see
/// [`check_ram_fits`]), it is refused up front instead.
///
/// Only bites someone who raises `--ram` past 16 MiB without also
/// asking for a 32-bit CPU, since the default is exactly 16 MiB.
fn check_ram_addressable(ram_size: u32, cpu_type: CpuType) -> Result<(), String> {
    let addressable = addressable_bytes(cpu_type);
    if u64::from(ram_size) <= addressable {
        return Ok(());
    }
    let model = cpu_model_name(cpu_type);
    Err(format!(
        "--ram {ram_size} is more address space than a {model} can reach: that CPU has a \
         24-bit address bus, so it can only address {addressable} bytes, and the guest \
         stack at the top of a larger space would be at an address it cannot express -- \
         ask for a 32-bit address bus with --cpu 68020 (or any later model), or lower the \
         size to {addressable} or less (--ram on the command line, RAM= in a config file)"
    ))
}

/// Resolves what `cpu_type`/`fpu` actually mean together (issues #167/
/// #174): the full M68040 and M68060 always have their on-die FPU on
/// real hardware (see [`attn_flags_for`]'s doc), so for those two the
/// *effective* FPU presence defaults to `true` -- unlike every other
/// model, where it defaults to `false` (the 68020/68030's external
/// 68881/68882 is genuinely optional, and everything older has no
/// coprocessor interface at all). Before #174's fix, a plain
/// `--cpu 68060` (no `--fpu`/`--no-fpu` given) inherited the global
/// `false` default and ran as an FPU-less 68060 -- so an ordinary
/// `-m68020-60 -m68881` binary died on its first FPU instruction
/// unless `--fpu` was explicitly spelled out, while the equivalent
/// plain `--cpu 68040` ran it fine (the `m68k` crate ignores
/// `fpu_present` for the 68040, modeling FPU absence through its EC/LC
/// types instead) -- the two full chips disagreeing about the same
/// default.
///
/// Returns `(effective CpuType, effective fpu_present, substituted)`:
///
/// - `--cpu 68040` + explicit `--no-fpu` (or a config file's
///   `FPU=false`): substituted to `CpuType::M68EC040` (issue #167) --
///   the model the `m68k` crate itself treats as having no on-die FPU
///   at all (`--cpu 68lc040` would do equally well; `M68EC040` is the
///   one concrete choice since this runtime doesn't model the MMU
///   either has). `substituted` is `true` so [`run`] prints a one-line
///   note (see [`Options::cpu_fpu_substituted`]) -- a silent
///   reinterpretation of what `--cpu` actually names would be its own
///   kind of surprise.
/// - `--cpu 68040`/`--cpu 68060` otherwise: `fpu` defaults to `true`
///   (the on-die FPU real hardware always has); an explicit `--fpu` is
///   a harmless no-op, and an explicit `--cpu 68060 --no-fpu` keeps
///   `fpu_present = false` -- the FPU-less 68LC060/68EC060, which the
///   `m68k` crate models directly through this flag (unlike the 68040)
///   and which exec's default trap code (ExecBase.TaskTrapCode) makes fail cleanly
///   rather than crash.
/// - Every other model: `fpu` defaults to `false`, exactly as before.
fn resolve_cpu_and_fpu(cpu_type: Option<CpuType>, fpu: Option<bool>) -> (CpuType, bool, bool) {
    let cpu = cpu_type.unwrap_or(CpuType::M68000);
    match (cpu, fpu) {
        (CpuType::M68040, Some(false)) => (CpuType::M68EC040, false, true),
        (CpuType::M68040 | CpuType::M68060, _) => (cpu, fpu.unwrap_or(true), false),
        _ => (cpu, fpu.unwrap_or(false), false),
    }
}

/// Refuses `--clock-mhz` together with `jit` set (issue #102): `jit`
/// only ever becomes `true` via an explicit override -- `--jit` on the
/// command line, or `JIT=true` in a config file -- since
/// [`resolve`]'s own default is `false` (see [`Cli`]'s `--jit`/
/// `--no-jit` doc). There is therefore no "default-on JIT" case this
/// could spuriously trip on: every `jit == true` this ever sees really
/// was asked for, by someone, somewhere. `jit_source` (see
/// [`JitSource`]) says which -- used only to phrase the error message
/// around whichever one it actually was, so a `JIT=true` sitting
/// forgotten in a config file doesn't get blamed on a `--jit` the user
/// never typed on this command line.
///
/// The combination is refused rather than one flag silently winning
/// (the way `--sanitize` silently forces the JIT off) because there is
/// no approximate answer to fall back to here: `run_batch` (the JIT's
/// execution path) never surfaces a cycle count at all -- see
/// `volamos_core::backend::M68kCpu::set_clock_mhz`'s doc -- so
/// `--clock-mhz` would have literally nothing to derive `ReadEClock`'s
/// reported time from. Reporting `0` or falling back to the host clock
/// without saying so would silently give a benchmark run numbers that
/// don't mean what `--clock-mhz` promised; an explicit error is the
/// honest answer.
fn check_clock_mhz_jit(
    clock_mhz: Option<f64>,
    jit: bool,
    jit_source: JitSource,
) -> Result<(), String> {
    if !(clock_mhz.is_some() && jit) {
        return Ok(());
    }
    let how_to_fix = match jit_source {
        JitSource::CommandLine => "drop --jit (or pass --no-jit, the default)",
        JitSource::ConfigFile => {
            "pass --no-jit on the command line to override it, or drop JIT=true from your \
             ~/.volamos/.volamos config file"
        }
        JitSource::Default => {
            unreachable!("jit_source is Default whenever jit is false, but jit is true here")
        }
    };
    Err(format!(
        "--clock-mhz cannot be combined with --jit: the trace JIT (run_batch) never tracks a \
         cycle count, so there is nothing for --clock-mhz to derive ReadEClock's emulated time \
         from -- {how_to_fix} to use --clock-mhz"
    ))
}

/// Refuses `--clock-mhz` together with `--sanitize` (issue #102 code
/// review): `M68kCpu::run_via_cycles` -- the execution path
/// `--clock-mhz` switches [`Cpu::run`](volamos_core::cpu::Cpu::run) to
/// -- never calls the per-instruction sanitizer hooks
/// (`sanitize_before_instruction`/`sanitize_after_instruction`) the
/// ordinary `run_batch` path calls on every single instruction when a
/// shadow map is installed: no `set_current_pc` publication, no
/// `check_return`/`record_call` shadow-call-stack bookkeeping, no
/// `update_stack_pointer` below-`A7` tracking. Running both flags
/// together wouldn't merely be slower or imprecise -- key parts of the
/// detector would be silently dead (a stale shadow call stack
/// comparing new returns against frames from far earlier in the run)
/// or attributing every violation in a whole cycle-budget's worth of
/// instructions to one stale PC, while `--sanitize` still prints its
/// normal-looking "no violations" or "N violations" summary as if
/// everything had been checked.
///
/// [`check_clock_mhz_jit`]'s own doc makes the applicable argument:
/// "an explicit error is the honest answer" beats a silently
/// compromised result, and that applies at least as strongly to a
/// safety/correctness tool quietly running with its instrumentation
/// half-disabled as it does to `--clock-mhz` having no cycle count to
/// read. Wiring the sanitizer hooks into `run_via_cycles` properly
/// (matching `run_batch`'s shadow-map-forces-batches-of-one treatment)
/// is future work, not something to fake with a doc-comment caveat.
fn check_clock_mhz_sanitize(clock_mhz: Option<f64>, sanitize_enabled: bool) -> Result<(), String> {
    if clock_mhz.is_some() && sanitize_enabled {
        return Err(
            "--clock-mhz cannot be combined with --sanitize: the cycle-counted execution path \
             --clock-mhz uses (M68kCpu::run_via_cycles) does not run the sanitizer's \
             per-instruction shadow-map hooks, so --sanitize's checks would be silently \
             incomplete rather than merely slow -- drop one of the two flags"
                .to_string(),
        );
    }
    Ok(())
}

/// Checks that `stack_size` plus [`MIN_HEAP_HEADROOM`] actually fits
/// between `load_end` (the loaded program's own end address) and
/// `ram_size` (the top of the guest address space) -- see
/// [`MIN_HEAP_HEADROOM`]'s doc for why this check exists: without it,
/// a `--stack` too close to or exceeding `--ram` leaves
/// [`Runtime::new`]'s own guest heap setup no room at all, which
/// panics deep inside guest-heap allocation instead of failing
/// cleanly.
fn check_ram_fits(load_end: u32, stack_size: u32, ram_size: u32) -> Result<(), String> {
    let required = load_end
        .checked_add(stack_size)
        .and_then(|v| v.checked_add(MIN_HEAP_HEADROOM));
    match required {
        Some(required) if required <= ram_size => Ok(()),
        _ => Err(format!(
            "--stack {stack_size} doesn't fit in the contiguous guest RAM at address 0 \
             ({ram_size} bytes; its size comes from --ram, or --chip/--fast, or the default): \
             the loaded program ends at {load_end:#x}, and there must be room for the stack \
             plus at least {MIN_HEAP_HEADROOM} bytes of guest heap after that -- increase \
             --ram or decrease --stack"
        )),
    }
}

/// Builds the independent `Runtime`/`CpuCore`/`FlatMemory` a nested
/// `System()`/`Execute()` run executes in -- everything
/// [`run_nested_program`] does before calling [`Runtime::run`], factored
/// out so a test can construct one and inspect/run it directly (the
/// `i32` exit code `run_nested_program` returns collapses every
/// construction failure *and* every runtime error to `-1`, which makes
/// issue #167's fix unobservable at that boundary -- this returns the
/// `Runtime` itself instead). `None` on any of the same early-exit
/// conditions `run_nested_program` used to inline (unreadable file, bad
/// hunk file, load failure, oversized load vs. `--ram`/`--stack`, a
/// `--uae-debug`/`--emu68-debug` port reservation failure, or a bad
/// `Vfs` config).
#[allow(clippy::too_many_arguments)] // internal helper; one param per thing a nested run inherits from its parent
fn build_nested_runtime(
    program: &volamos_core::dosseg::ProgramSource,
    args: &[u8],
    vfs_config: Option<VfsConfig>,
    stack_size: u32,
    layout: volamos_core::memmap::MemoryLayout,
    cpu_type: CpuType,
    fpu: bool,
    jit: bool,
    sanitize: &InstrumentationOptions,
    clock_mhz: Option<f64>,
    cache: bool,
    mem_wait: Option<MemWaitModel>,
    fpsp: Fpsp,
    stack_report: bool,
    net: Net,
    libs_dir_override: bool,
    cpu_library: Option<&str>,
    mounts: &volamos_core::dispatch::SharedMounts,
) -> Option<Runtime<M68kCpu>> {
    let bytes = program.read().ok()?;
    // Only to refuse what is not a hunk executable before a runtime is built;
    // the seglist is made from the file again by `load_top_level_program`.
    loader::parse(&bytes).ok()?;
    let ram_size = layout.contiguous_prefix().0 as u32;
    let mut mem = new_guest_memory(&layout, cpu_type);
    // Right after construction, before the program is loaded into it --
    // harmless either way (see `FlatMemory::enable_sanitizer`'s doc for
    // why the default `Valid` shadow state makes the ordering a
    // non-issue), this is just the more obvious place to put the call.
    if sanitize.enabled {
        mem.enable_sanitizer();
        sanitize.apply(&mut mem);
    }
    // --cache (issue #148): a nested System()/Execute() run shares the
    // parent's --cache setting, same as it shares --cpu/--clock-mhz;
    // `icache_size_for_cpu` returning `None` (68000/68010/scc68070)
    // makes this a no-op there regardless of `cache`.
    if cache && let Some(size) = icache_size_for_cpu(cpu_type) {
        mem.enable_icache(size);
    }
    // --mem-wait: inherited by a nested System()/Execute() run exactly
    // as --cache/--cpu/--clock-mhz are; see `dcache_size_for_cpu`.
    if let Some(model) = mem_wait {
        mem.enable_mem_timing(dcache_geometry_for_cpu(cpu_type), model);
    }
    enable_fetch_stall_for_cpu(&mut mem, cpu_type, cache, mem_wait);
    sanitize.install_debug_ports(&mut mem, cpu_type);
    // The program is loaded through the guest heap once the runtime exists
    // (below), as the top-level run does it (issue #680): a seglist, as
    // `LoadSeg` makes one.
    check_ram_fits(TRAP_TABLE_END, stack_size, ram_size).ok()?;

    let config = StartConfig {
        entry: 0, // set by load_top_level_program, below
        load_end: TRAP_TABLE_END,
        args: Vec::new(),
        raw_command_line: Some(args.to_vec()),
        stack_size,
        attn_flags: attn_flags_for(cpu_type, fpu, cpu_library.is_some()),
        program_name: program.file_name(),
        memory_layout: Some(layout),
    };
    let mut cpu = M68kCpu::with_config(cpu_type, fpu);
    // The sanitizer's shadow-map checks only run through
    // `FlatMemory`'s own `AddressSpace` methods; the JIT's `fast_mem`
    // raw-pointer path bypasses them entirely, so `--sanitize` forces
    // the JIT off here regardless of `jit` -- see
    // `AddressBus::fast_mem`'s doc comment on `FlatMemory` for why this
    // is belt-and-braces (that impl already returns `None` once a
    // shadow map is installed, but making it explicit here means a
    // nested run never even attempts the JIT path in the first place).
    cpu.set_jit(jit && !sanitize.forces_interpreter());
    // --clock-mhz (issue #102): the top-level run already validated
    // this against `jit` (see `check_clock_mhz_jit`) before this
    // nested-run closure was ever installed, so `jit`/`clock_mhz` here
    // are the same already-consistent pair -- a nested System()/
    // Execute() run gets its own fresh cycle counter, starting at `0`
    // again, same as its own fresh CPU.
    cpu.set_clock_mhz(clock_mhz);
    // --fpsp (issue #129, extended to --cpu 68040 by issue #217):
    // a nested System()/Execute() run shares the parent's --fpsp
    // setting, same as it shares --cpu/--fpu.
    fpsp.apply(&mut cpu);
    let mut runtime = Runtime::new(cpu, mem, config);
    // A nested System()/Execute() run is still the real CLI process --
    // see Runtime::enable_host_break_folding's doc (issue #210).
    runtime.enable_host_break_folding();
    // --stack-report: a nested System()/Execute() run shares the
    // parent's --stack-report setting, same as --cache/--fpsp
    // above -- its own report just isn't surfaced anywhere yet (nothing
    // calls stack_usage_report() on a nested Runtime), matching
    // --clock-mhz's own cycle count for a nested run today.
    if stack_report {
        runtime.enable_stack_report();
    }
    sanitize.reserve_debug_ports(&mut runtime).ok()?;
    if sanitize.dirty_heap {
        runtime.enable_dirty_heap();
    }
    if sanitize.enabled {
        // The shadow map installed on `mem` above only records what it
        // is told to poison; this is what makes the heap actually
        // reserve and report redzones around guest allocations.
        runtime.enable_heap_sanitizer();
    }

    if let Some(vfs_config) = vfs_config {
        let vfs = Vfs::new(vfs_config).ok()?;
        runtime.set_vfs(vfs);
    }
    // Issue #461: the parent's scsi.device units, with their disks and
    // media, so a command it starts (tdeject, say) acts on the same disk,
    // and its disk-image volumes. After the Vfs, as in
    // build_runtime_with_vfs.
    runtime.attach_shared_mounts(mounts).ok()?;
    if libs_dir_override {
        runtime.enable_libs_dir_override();
    }
    match program {
        volamos_core::dosseg::ProgramSource::Host(host_path) => {
            runtime.set_program_dir(&dir_of(host_path));
        }
        // On a volume held in a disk image: PROGDIR: is its directory there.
        volamos_core::dosseg::ProgramSource::Device { .. } => {
            if let Some(dir) = program.device_dir()
                && let Err(code) = runtime.set_program_dir_device(&dir)
            {
                // The program still runs, but anything it opens through
                // PROGDIR: would not be found.
                eprintln!(
                    "volamos: warning: PROGDIR: for {} could not be set (error {code})",
                    program.display()
                );
            }
        }
    }
    if let Some(access) = net.access() {
        runtime.enable_bsdsocket(access);
    }
    // `--cpu-library` is system-wide on a real machine, so a nested
    // System()/Execute() run opens it again: its runtime starts with none.
    if let Some(name) = cpu_library {
        runtime.prepare_cpu_library(name).ok()?;
    }
    // After the volumes and the Vfs are in place: the loader opens the file
    // through them.
    match program {
        volamos_core::dosseg::ProgramSource::Host(host_path) => {
            runtime.load_top_level_program(host_path).ok()?;
        }
        volamos_core::dosseg::ProgramSource::Device { name, .. } => {
            runtime.load_top_level_device_program(name).ok()?;
        }
    }

    Some(runtime)
}

/// How many commands deep `System()`/`Execute()` goes: a command started by
/// the program is level 1, one it starts is level 2, and so on. Past this a
/// `System()` fails with `-1`, so a program that runs itself can't use up the
/// host's stack.
const MAX_NESTED_COMMANDS: u32 = 8;

#[allow(clippy::too_many_arguments)] // internal helper; one param per thing a nested run inherits from its parent
fn run_nested_program(
    program: &volamos_core::dosseg::ProgramSource,
    args: &[u8],
    local_vars: &[(Vec<u8>, Vec<u8>)],
    vfs_config: Option<VfsConfig>,
    stack_size: u32,
    layout: volamos_core::memmap::MemoryLayout,
    cpu_type: CpuType,
    fpu: bool,
    jit: bool,
    sanitize: InstrumentationOptions,
    clock_mhz: Option<f64>,
    cache: bool,
    mem_wait: Option<MemWaitModel>,
    fpsp: Fpsp,
    stack_report: bool,
    net: Net,
    libs_dir_override: bool,
    cpu_library: Option<String>,
    run_limits: volamos_core::cpu::RunLimits,
    mounts: &volamos_core::dispatch::SharedMounts,
    depth: u32,
) -> i32 {
    // What a command this one starts is built from: the same as this run's
    // own, so the copies are taken before they are handed to its builder.
    let for_children = (depth < MAX_NESTED_COMMANDS).then(|| {
        (
            vfs_config.clone(),
            layout.clone(),
            sanitize.clone(),
            cpu_library.clone(),
            run_limits.clone(),
        )
    });
    let Some(mut runtime) = build_nested_runtime(
        program,
        args,
        vfs_config,
        stack_size,
        layout,
        cpu_type,
        fpu,
        jit,
        &sanitize,
        clock_mhz,
        cache,
        mem_wait,
        fpsp,
        stack_report,
        net,
        libs_dir_override,
        cpu_library.as_deref(),
        mounts,
    ) else {
        return -1;
    };
    // --timeout/--max-instructions cover the whole run: a limit reached
    // here ends this command (-1 to its caller) and then the caller,
    // at its own next check.
    let flush_each_write = run_limits.stop.is_some();
    runtime.set_run_limits(run_limits);
    // The command's shell starts with a copy of the caller's local
    // variables (NP_CopyVars, see SystemRequest::local_vars).
    for (name, value) in local_vars {
        runtime.set_local_var(name, value);
    }
    // A command can start commands of its own (`sc` runs `slink`), as the
    // program that started it does. Bounded, so a program that runs itself
    // ends in a failed System() rather than in the host's stack.
    if let Some((vfs_config, layout, sanitize, cpu_library, run_limits)) = for_children {
        let own_mounts = runtime.shared_mounts();
        runtime.set_system_runner(move |req| {
            run_nested_program(
                &req.program,
                &req.args,
                &req.local_vars,
                vfs_config.clone(),
                stack_size,
                layout.clone(),
                cpu_type,
                fpu,
                jit,
                sanitize.clone(),
                clock_mhz,
                cache,
                mem_wait,
                fpsp,
                stack_report,
                net,
                libs_dir_override,
                cpu_library.clone(),
                run_limits.clone(),
                &volamos_core::dispatch::SharedMounts {
                    cwd: req.device_cwd,
                    command_dirs: req.command_dirs.clone(),
                    ..own_mounts.clone()
                },
                depth + 1,
            )
        });
    }

    let stdout = io::stdout();
    let mut out = GuestStdout::new(stdout.lock(), flush_each_write);
    let result = match runtime.run(&mut out, None) {
        // Said here, where the time went; the caller then stops at its
        // own next check and reports too.
        Err(e @ volamos_core::dispatch::RuntimeError::LimitReached { .. }) => {
            eprintln!(
                "volamos: {} (run by System()/Execute()): {e}",
                program.display()
            );
            -1
        }
        other => other.unwrap_or(-1),
    };
    if runtime.cpu_library_open_failed() {
        eprintln!(
            "volamos: --cpu-library: OpenLibrary failed in the nested run of {}, so it was not run",
            program.display()
        );
    }
    // Nested runs parse their own executable locally and don't keep the
    // result around; source-location lookup is a top-level nicety, so
    // these report plain addresses. The return code stays the guest's:
    // it goes back to the calling program as System()'s result, not to
    // a host harness.
    runtime.exempt_cpu_library_from_sanitizer();
    report_sanitizer_violations(&runtime, None);
    result
}

/// The map file `slink` wrote for `program` (`MAP prog.map H`, or `sc ... MAP`):
/// `prog.map` beside it, or `prog` with its extension replaced by `.map`. It
/// tells `--gdbserver` where each module's data and BSS are, for the
/// variables that no exported symbol places. `None` without one, or when the
/// file is not a link map.
fn read_link_map(program: &Path) -> Option<(PathBuf, volamos_core::linkmap::LinkMap)> {
    let mut appended = program.as_os_str().to_owned();
    appended.push(".map");
    [PathBuf::from(appended), program.with_extension("map")]
        .into_iter()
        .find_map(|path| {
            let bytes = std::fs::read(&path).ok()?;
            let map = volamos_core::linkmap::LinkMap::parse(&String::from_utf8_lossy(&bytes))?;
            Some((path, map))
        })
}

/// Builds a [`Runtime`] and installs its `Vfs`/`PROGDIR:` from `opts`
/// (see [`run`]). `mem`/`config` are already fully built by the caller --
/// this only handles the `Vfs`/program-dir wiring.
fn build_runtime_with_vfs(
    opts: &Options,
    cpu: M68kCpu,
    mem: FlatMemory,
    config: StartConfig,
    vfs_config: Option<VfsConfig>,
) -> Result<Runtime<M68kCpu>, String> {
    let mut runtime = Runtime::new(cpu, mem, config);
    // Only the real CLI opts into folding a host SIGINT/SIGTERM into the
    // guest's SIGBREAKF_CTRL_C (issue #210) -- see
    // Runtime::enable_host_break_folding's doc for why this is opt-in
    // rather than Runtime::new's default.
    runtime.enable_host_break_folding();
    if opts.stack_report {
        runtime.enable_stack_report();
    }
    opts.sanitize.reserve_debug_ports(&mut runtime)?;
    if let Some(vfs_config) = vfs_config {
        let vfs =
            Vfs::new(vfs_config).map_err(|e| format!("couldn't set up volumes/assigns: {e}"))?;
        runtime.set_vfs(vfs);
    }
    // Issue #461: a bad image path, a locked file or a taken unit number
    // fails here, before the guest runs. After the Vfs is set, so that
    // `mount=NAME` is checked against the volumes and assigns it has.
    // Units named with `,unit=N` first, so an image numbered in order can't
    // take one a later option asked for.
    let (named, numbered): (Vec<_>, Vec<_>) = opts.disks.iter().partition(|d| d.unit.is_some());
    for spec in named.into_iter().chain(numbered) {
        let (_, warnings) = runtime.add_disk_image(spec)?;
        for warning in warnings {
            eprintln!("volamos: warning: {warning}");
        }
    }
    if let Some(dir) = &opts.libs_dir {
        for name in libs_dir_ignored(dir) {
            eprintln!(
                "volamos: warning: --libs-dir: not using {}, volamos always uses its own {}",
                dir.join(&name).display(),
                name.to_ascii_lowercase()
            );
        }
        runtime.enable_libs_dir_override();
    }
    runtime.set_program_dir(&dir_of(Path::new(&opts.program)));
    for (name, value) in &opts.vars {
        runtime.set_local_var(name.as_bytes(), value.as_bytes());
    }
    // After the volumes and disk images: a directory on one can be locked.
    for dir in runtime.set_command_dirs(&opts.path) {
        eprintln!("volamos: warning: --path/PATH: can't lock {dir}");
    }
    if let Some(access) = opts.net.access() {
        runtime.enable_bsdsocket(access);
    }
    if let Some(sink) = make_audio_sink(opts)? {
        runtime.enable_audio(sink);
    }
    if opts.sanitize.enabled {
        // Pairs with the `mem.enable_sanitizer()` `run` already did: that
        // installs the shadow map, this makes the heap reserve redzones and
        // quarantine freed blocks so there is something for
        // `crate::execmem`'s handlers to poison. The program's own
        // segments are heap blocks too (issue #680), so under `--sanitize`
        // they have redzones, and a segment the program frees is
        // quarantined like any block.
        runtime.enable_heap_sanitizer();
    }
    if opts.sanitize.dirty_heap {
        runtime.enable_dirty_heap();
    }
    Ok(runtime)
}

/// The guest's wall clock (issue #454): `--date`/`DATE`, else
/// `SOURCE_DATE_EPOCH` (`source_date_epoch`, as the environment holds it),
/// else the host's. Frozen at that time unless `--date-advance`.
fn wall_clock(
    date: Option<i64>,
    advance: bool,
    source_date_epoch: Option<&str>,
) -> Result<volamos_core::dosdate::WallClock, String> {
    use volamos_core::dosdate::WallClock;
    let secs = match (date, source_date_epoch) {
        (Some(secs), _) => Some(secs),
        // An empty variable is not set, as reproducible-build tools treat it.
        (None, Some(value)) if !value.trim().is_empty() => {
            // Seconds only: the variable's own definition. Clamped to what
            // an Amiga clock holds rather than refused: it is often set
            // ambient, by tools that use 0 or 1, for the whole environment.
            let value = value.trim();
            if !value.bytes().all(|b| b.is_ascii_digit()) {
                return Err(format!(
                    "SOURCE_DATE_EPOCH expects Unix seconds, got {value:?}"
                ));
            }
            let first = config::AMIGA_EPOCH_UNIX_SECS;
            let secs = value.parse::<i64>().unwrap_or(i64::MAX);
            Some(secs.clamp(first, first + i64::from(u32::MAX)))
        }
        _ => None,
    };
    match (secs, advance) {
        (Some(secs), false) => Ok(WallClock::Frozen(secs)),
        (Some(secs), true) => Ok(WallClock::From(secs)),
        (None, true) => Err("--date-advance needs --date (or SOURCE_DATE_EPOCH)".to_string()),
        (None, false) => Ok(WallClock::Host),
    }
}

fn run(opts: &Options) -> Result<i32, String> {
    set_terminal_filter(opts)?;
    volamos_core::dosdate::set_wall_clock(wall_clock(
        opts.date,
        opts.date_advance,
        std::env::var("SOURCE_DATE_EPOCH").ok().as_deref(),
    )?);
    // Before anything is read or loaded: these depend only on the
    // flags, and a run that violates any of them fails much later in a
    // way that does not point at them. --jit is checked before
    // --sanitize (matching the doc comments' own ordering) purely so
    // a run that somehow violates both reports the --jit conflict
    // first -- there's no other significance to the order.
    if opts.cpu_fpu_substituted {
        eprintln!(
            "volamos: --cpu 68040 --no-fpu: the full 68040 always has its on-die FPU on real \
             hardware, so running as --cpu 68ec040 instead (which really has no FPU) -- pass \
             --cpu 68ec040 or --cpu 68lc040 directly to avoid this note"
        );
    }
    if opts.sanitize.emu68_debug && addressable_bytes(opts.cpu_type) < (1 << 32) {
        eprintln!(
            "volamos: emu68-debug: the port at 0xDEADBEEF is inactive with --cpu {}: that CPU \
             masks addresses to 24 bits (use --cpu 68020 or later)",
            cpu_model_name(opts.cpu_type)
        );
    }
    check_clock_mhz_jit(opts.clock_mhz, opts.jit, opts.jit_source)?;
    check_clock_mhz_sanitize(opts.clock_mhz, opts.sanitize.enabled)?;
    check_mem_wait_clock_mhz(opts.mem_wait, opts.clock_mhz)?;
    if opts.geiger_profile.is_some() && opts.clock_mhz.is_none() {
        return Err(
            "--geiger-profile needs --clock-mhz: a sample is taken every so many emulated \
             cycles, and only --clock-mhz's execution path keeps a cycle count -- add \
             --clock-mhz N (the CPU's clock) to use it"
                .to_string(),
        );
    }
    if opts.gdbserver.is_some() && opts.timeout.is_some() {
        return Err(
            "--gdbserver cannot be combined with --timeout: the time a program spends \
             stopped in the debugger would count against it (--max-instructions still \
             applies)"
                .to_string(),
        );
    }

    let bytes = std::fs::read(&opts.program)
        .map_err(|e| format!("couldn't read '{}': {e}", opts.program))?;

    let hunk_file = loader::parse(&bytes).map_err(|e: LoadError| {
        format!("'{}' is not a valid hunk executable: {e}", opts.program)
    })?;

    let mut cpu = M68kCpu::with_config(opts.cpu_type, opts.fpu);
    // See run_nested_program's matching comment: --sanitize always wins
    // over --jit, since the JIT's fast_mem path would otherwise bypass
    // every shadow-map check.
    cpu.set_jit(opts.jit && !opts.sanitize.forces_interpreter());
    // --clock-mhz (issue #102): already validated against --jit above,
    // so this is never fighting the JIT for control of Cpu::run -- see
    // M68kCpu::set_clock_mhz's doc for how the two would conflict if it
    // weren't.
    cpu.set_clock_mhz(opts.clock_mhz);
    // --fpsp (issue #129, extended to --cpu 68040 by issue #217):
    // each flag is only meaningful for its own `CpuType` (`M68060`/
    // `M68040` respectively), but harmless to set unconditionally for
    // any other model.
    opts.fpsp.apply(&mut cpu);
    let program_name = program_name_from_path(std::path::Path::new(&opts.program));
    let vfs_config = vfs_config_from_opts(opts);

    // The program is loaded the way `LoadSeg` loads it (issue #680): each hunk
    // a guest-heap block with the real AmigaOS size and next-segment
    // longwords before it, so a program may rely on them (an overlay
    // manager reads its own next_seg; an executable packer's stub walks the
    // seglist and `FreeMem`s its own segment; both are what a flat load
    // could not give), on `HUNKF_CHIP`/`FAST` placement, and on its segments
    // being `AllocMem` blocks. `Runtime::load_top_level_program`'s doc has the
    // rest. `--workbench` and `--shell` need the seglist as well: it is the
    // message's sm_Segment.
    let mut runtime = {
        // The stack is checked against RAM before the heap is set up: an
        // oversized `--stack` panicked deep in heap setup instead of failing
        // cleanly (issue #363).
        check_ram_fits(TRAP_TABLE_END, opts.stack_size, opts.ram_size)?;
        let mut mem = new_guest_memory(&opts.layout, opts.cpu_type);
        // Right after construction, before anything is loaded into it
        // -- harmless either way, see FlatMemory::enable_sanitizer's
        // doc on why the default Valid shadow state makes the ordering
        // a non-issue; this is simply the more obvious place to put it.
        if opts.sanitize.enabled {
            mem.enable_sanitizer();
            opts.sanitize.apply(&mut mem);
        }
        // --cache (issue #148): see `icache_size_for_cpu`'s doc for the
        // per-`--cpu` sizing; `None` there (68000/68010/scc68070) makes
        // this a no-op regardless of `opts.cache`.
        if opts.cache
            && let Some(size) = icache_size_for_cpu(opts.cpu_type)
        {
            mem.enable_icache(size);
        }
        // --mem-wait (issue #148): the data cache is sized by --cpu and
        // may legitimately be 0 bytes (a 68020 has no data cache), so
        // unlike --cache there's no `None` case to skip -- a part with
        // no cache still pays for its accesses.
        if let Some(model) = opts.mem_wait {
            mem.enable_mem_timing(dcache_geometry_for_cpu(opts.cpu_type), model);
        }
        enable_fetch_stall_for_cpu(&mut mem, opts.cpu_type, opts.cache, opts.mem_wait);
        opts.sanitize.install_debug_ports(&mut mem, opts.cpu_type);
        let config = StartConfig {
            entry: 0, // overridden by load_top_level_program below
            load_end: TRAP_TABLE_END,
            args: Vec::new(),
            raw_command_line: Some(guest_command_line(opts)),
            stack_size: opts.stack_size,
            attn_flags: attn_flags_for(opts.cpu_type, opts.fpu, opts.cpu_library.is_some()),
            program_name,
            memory_layout: Some(opts.layout.clone()),
        };
        let mut runtime = build_runtime_with_vfs(opts, cpu, mem, config, vfs_config.clone())?;
        runtime
            .load_top_level_program(std::path::Path::new(&opts.program))
            .map_err(|e| {
                // ERROR_NO_FREE_STORE: the heap, which also holds the stack,
                // has no room for a hunk (this was once the flat load's
                // `check_ram_fits` message).
                let hint = if e == 103 {
                    " (not enough memory: the program and --stack have to fit in --ram)"
                } else {
                    ""
                };
                format!("couldn't LoadSeg '{}': IoErr {e}{hint}", opts.program)
            })?;
        runtime
    };
    // Where the hunks went, for the reports that name addresses (issue #74);
    // an overlay executable's are not all loaded up front.
    let loaded: Option<loader::LoadResult> = if hunk_file.overlay.is_some() {
        None
    } else {
        runtime.top_level_load_result()
    };

    if opts.shell {
        runtime
            .start_as_shell()
            .map_err(|e| format!("--shell: {e}"))?;
    }

    if opts.workbench {
        let projects: Vec<PathBuf> = opts.guest_args_os.iter().map(PathBuf::from).collect();
        runtime
            .start_as_workbench(std::path::Path::new(&opts.program), &projects)
            .map_err(|e| format!("--workbench: {e}"))?;
    }

    // System()/Execute (Phase 3 stage 7): a nested program is loaded and
    // run through run_nested_program, sharing this run's volumes/assigns
    // and --stack size -- see volamos_core::dosseg's module docs.
    // RunCommand does NOT go through this path (issues #8/#156): it
    // overlays the calling process in place instead, entirely within
    // volamos_core::dosseg::run_command_handler.
    let nested_stack_size = opts.stack_size;
    let nested_layout = opts.layout.clone();
    let nested_cpu_type = opts.cpu_type;
    let nested_fpu = opts.fpu;
    let nested_jit = opts.jit;
    let nested_sanitize = opts.sanitize.clone();
    let nested_clock_mhz = opts.clock_mhz;
    let nested_cache = opts.cache;
    let nested_mem_wait = opts.mem_wait;
    let nested_fpsp = opts.fpsp;
    let nested_stack_report = opts.stack_report;

    let nested_net = opts.net;
    let nested_libs_dir_override = opts.libs_dir.is_some();
    let cpu_library_name = opts
        .cpu_library
        .as_deref()
        .map(cpu_library_open_name)
        .transpose()?;
    let nested_cpu_library = cpu_library_name.clone();
    // Started here, before the System() runner below captures the
    // limits; dropping `watchdog` once the guest is done is what tells a
    // --timeout watchdog the run is over, so the reports below can't be
    // cut short by it.
    let (limits, watchdog) = run_limits(opts);
    runtime.set_run_limits(limits.clone());
    let nested_limits = limits.clone();
    // The disks and volumes are fixed from here on; where the guest's
    // current directory is when it calls System() is not, and comes with
    // each request.
    let nested_mounts = runtime.shared_mounts();
    runtime.set_system_runner(move |req| {
        run_nested_program(
            &req.program,
            &req.args,
            &req.local_vars,
            vfs_config.clone(),
            nested_stack_size,
            nested_layout.clone(),
            nested_cpu_type,
            nested_fpu,
            nested_jit,
            nested_sanitize.clone(),
            nested_clock_mhz,
            nested_cache,
            nested_mem_wait,
            nested_fpsp,
            nested_stack_report,
            nested_net,
            nested_libs_dir_override,
            nested_cpu_library.clone(),
            nested_limits.clone(),
            &volamos_core::dispatch::SharedMounts {
                cwd: req.device_cwd,
                command_dirs: req.command_dirs.clone(),
                ..nested_mounts.clone()
            },
            1,
        )
    });

    let stdout = io::stdout();
    let mut out = GuestStdout::new(stdout.lock(), opts.timeout.is_some());

    let verbose = opts.verbose;
    let snoop = opts.snoop;
    let mut trace = move |event: &TraceEvent| {
        if verbose {
            eprintln!("volamos: {event}");
        } else if snoop && let Some(detail) = &event.detail {
            eprintln!("snoop: {detail}");
        }
    };

    // Everything that picks where the program starts has run by now, so the
    // prologue that opens the CPU library can jump to the right place.
    let program_start = volamos_core::cpu::Cpu::pc(runtime.cpu());
    let profiling =
        opts.profile.is_some() || opts.coverage.is_some() || opts.geiger_profile.is_some();
    if profiling {
        // An overlay executable's hunks are not all loaded up front, so there
        // is nothing to name addresses by: refused before a slow run that
        // could not be reported.
        if hunk_file.overlay.is_some() {
            return Err(
                "--profile, --coverage and --geiger-profile do not support overlay executables"
                    .to_string(),
            );
        }
        // A sample every clock/rate cycles of emulated time, for --geiger-profile.
        let sample_period = match (&opts.geiger_profile, opts.clock_mhz) {
            (Some(_), Some(mhz)) => Some((mhz * 1_000_000.0 / f64::from(opts.geiger_rate)) as u64),
            _ => None,
        };
        runtime.enable_profile(sample_period);
    }
    if let Some(name) = &cpu_library_name {
        runtime.prepare_cpu_library(name)?;
    }
    let run_result = match opts.gdbserver {
        Some(listen) => {
            // gdb stops at a sanitizer violation at a PC not hit before,
            // from the program's start on.
            if let Some(shadow) = runtime.memory_mut().shadow_mut() {
                shadow.track_sites = true;
            }
            // The overlay path has no `LoadResult`: gdb then gets no
            // offsets, and its symbols keep the hunk file's own addresses.
            let link_map = read_link_map(Path::new(&opts.program));
            let usable = link_map.as_ref().filter(|(_, map)| map.fits(&hunk_file));
            let link_map_note = link_map.as_ref().map(|(path, _)| {
                if usable.is_some() {
                    format!("volamos: gdbserver: using the link map {}", path.display())
                } else {
                    format!(
                        "volamos: gdbserver: ignoring {}: its hunks are not this \
                         program's, so it is the map of another link",
                        path.display()
                    )
                }
            });
            let program = loaded.as_ref().map(|load| gdbserver::LoadedProgram {
                file: &hunk_file,
                load,
                link_map: usable.map(|(_, map)| map),
                link_map_note,
            });
            let start = if opts.gdbserver_nowait {
                gdbserver::Start::AtOnce
            } else {
                gdbserver::Start::WithGdb
            };
            // A gdb that is waited for is to find the program at its own
            // first instruction: the prologue that opens a CPU library
            // runs first.
            let prologue = cpu_library_name
                .as_ref()
                .filter(|_| start == gdbserver::Start::WithGdb)
                .and_then(|_| gdbserver::run_to(&mut runtime, &mut out, &mut trace, program_start));
            match prologue {
                Some(ended) => Ok(ended),
                None => gdbserver::serve(
                    &mut runtime,
                    &mut out,
                    &mut trace,
                    listen,
                    start,
                    &limits,
                    program,
                ),
            }
        }
        None => Ok(runtime.run(&mut out, Some(&mut trace))),
    };
    drop(watchdog);
    for error in runtime.sync_disks() {
        eprintln!("volamos: {error}");
    }
    let mut limit_reached = false;
    let result = match run_result {
        // The debugger's own failure, already worded.
        Err(gdbserver_error) => Err(gdbserver_error),
        // --timeout/--max-instructions (issue #453): reported here, with
        // the guest's location, and exits 97 rather than 98.
        Ok(Err(volamos_core::dispatch::RuntimeError::LimitReached {
            kind,
            pc,
            instructions,
        })) => {
            let what = match kind {
                volamos_core::cpu::LimitKind::Instructions => {
                    "instruction limit reached".to_string()
                }
                volamos_core::cpu::LimitKind::Stopped => {
                    format!("timed out after {}s", opts.timeout.unwrap_or_default())
                }
            };
            let location = loaded
                .as_ref()
                .and_then(|load| load.lookup_location(&hunk_file, pc))
                .map(|loc| format!(" ({})", format_location(&loc)))
                .unwrap_or_default();
            eprintln!(
                "volamos: {}: {what} ({instructions} instructions), at {pc:#010x}{location}",
                opts.program
            );
            limit_reached = true;
            if report::active() {
                let location = loaded
                    .as_ref()
                    .and_then(|load| load.lookup_location(&hunk_file, pc))
                    .map(|loc| format_location(&loc));
                let kind = match kind {
                    volamos_core::cpu::LimitKind::Instructions => "instructions",
                    volamos_core::cpu::LimitKind::Stopped => "timeout",
                };
                report::set_detail(report::Json::object([
                    ("limit", report::Json::str(kind)),
                    ("instructions", report::Json::UInt(instructions)),
                    ("pc", report::Json::UInt(u64::from(pc))),
                    ("location", report::Json::opt(location, report::Json::Str)),
                ]));
            }
            Ok(LIMIT_EXIT_CODE)
        }
        Ok(other) => {
            if report::active()
                && let Err(error) = &other
                && let Some(detail) = failure_detail(error, |pc| {
                    loaded
                        .as_ref()
                        .and_then(|load| load.lookup_location(&hunk_file, pc))
                        .map(|loc| format_location(&loc))
                })
            {
                report::set_detail(detail);
            }
            other.map_err(|e| format!("{}: {e}", opts.program))
        }
    };
    let exempted = runtime.exempt_cpu_library_from_sanitizer();
    if exempted > 0 {
        eprintln!(
            "volamos: --cpu-library: {exempted} sanitizer event(s) from the library's own \
             code are not reported (it stands in for the CPU's microcode)"
        );
    }
    let violated =
        report_sanitizer_violations(&runtime, loaded.as_ref().map(|load| (&hunk_file, load)));
    let cold_rebooted = runtime.cold_rebooted();
    report_emulated_cycles(&runtime);
    if profiling {
        write_profile_outputs(
            &mut runtime,
            opts,
            loaded.as_ref().map(|load| (&hunk_file, load)),
        );
    }
    report_stack_usage(&runtime);
    let audio = runtime.finish_audio();
    if audio_requested(opts) {
        report_audio(opts, &audio);
    }
    if report::active() {
        report::set_audio(audio_json(opts, &audio));
        report::set_sections(
            sanitizer_json(&runtime, loaded.as_ref().map(|load| (&hunk_file, load))),
            stack_json(&runtime),
            clock_json(&runtime),
        );
    }
    if runtime.workbench_message_replied() == Some(false) && result.is_ok() {
        eprintln!(
            "volamos: {}: exited without replying to its WBStartup message \
             (Workbench would keep the program's segment locked)",
            opts.program
        );
    }
    // A Shell's own return value means nothing: it replies its startup
    // packet with the last command's return code, which is what `--shell`
    // exits with.
    let result = match (opts.shell, runtime.shell_return_code(), result) {
        (true, Some(code), Ok(_)) => Ok(code),
        (_, _, result) => result,
    };
    // The prologue ended the run with the open's failure, not the program's
    // own result: volamos's error (98), with what to look at.
    if runtime.cpu_library_open_failed() {
        return Err(format!(
            "--cpu-library {}: OpenLibrary failed, so the program was not run (a real \
             68040/68060 library needs mmu.library, found through LIBS: -- see -a/-V \
             -- and may show its own alert above)",
            opts.cpu_library
                .as_deref()
                .map_or_else(String::new, |p| p.display().to_string()),
        ));
    }
    if runtime.cpu_library_left_fpu_flags_clear() {
        eprintln!(
            "volamos: --cpu-library {}: the library left AFF_68881 and AFF_68882 clear in \
             AttnFlags, so programs that test AFF_68881 saw no FPU (a 68040/68060 library \
             sets them once its handlers are in)",
            opts.cpu_library
                .as_deref()
                .map_or_else(String::new, |p| p.display().to_string()),
        );
    }
    let guest_exit = result.as_ref().ok().copied();
    match result {
        // A limit's 97 says the run never finished, which neither the
        // sanitizer's 99 nor a shell's return code may hide.
        _ if limit_reached => {
            report::set_outcome(guest_exit, report::Reason::Limit);
            Ok(LIMIT_EXIT_CODE)
        }
        Ok(_) if violated => {
            report::set_outcome(guest_exit, report::Reason::Sanitizer);
            Ok(SANITIZER_EXIT_CODE)
        }
        other => {
            // An error is `main`'s to describe, with the detail noted above.
            if other.is_ok() {
                let reason = if cold_rebooted {
                    report::Reason::ColdReboot
                } else {
                    report::Reason::Normal
                };
                report::set_outcome(guest_exit, reason);
            }
            other
        }
    }
}

/// Prints `--stack-report`'s per-stack-region high-water-mark usage at
/// exit, once -- a no-op for every run without the flag (see
/// [`volamos_core::dispatch::Runtime::stack_usage_report`], which
/// returns `None` unless `--stack-report` was passed).
///
/// To stderr, like [`report_emulated_cycles`] and for the same reason
/// (the guest's own output is on stdout). Reported even when the run
/// ended in an error -- a guest that overflowed its stack is exactly
/// the case this report exists to explain, and the error alone doesn't
/// say how close every *other* stack region came.
///
/// One line per distinct stack region (plural for a program that
/// `StackSwap`ped), sorted by `sp_lower` (the order
/// [`volamos_core::dispatch::Runtime::stack_usage_report`] already
/// returns them in): `"stack at 0xADDR (task 0xADDR): N/M bytes used
/// (P%)"`. A run with no stack regions recorded at all (the guest made
/// no library call, so [`volamos_core::exectask::check_stack_bounds`]
/// never ran) prints nothing beyond a one-line "(no library call was
/// ever dispatched)" note, rather than silently looking identical to
/// `--stack-report` not having been passed.
fn report_stack_usage<C: volamos_core::cpu::Cpu + 'static>(runtime: &Runtime<C>) {
    let Some(entries) = runtime.stack_usage_report() else {
        return;
    };
    if entries.is_empty() {
        eprintln!("volamos: --stack-report: no library call was ever dispatched");
        return;
    }
    for entry in entries {
        let used = entry.bytes_used();
        let total = entry.bytes_total();
        let percent = if total == 0 {
            0.0
        } else {
            100.0 * f64::from(used) / f64::from(total)
        };
        eprintln!(
            "volamos: stack at {:#010x} (task {:#010x}): {used}/{total} bytes used ({percent:.1}%)",
            entry.sp_lower, entry.task
        );
    }
}

/// Prints the run's emulated cycle count and the wall time it
/// represents, once, at exit -- the whole point of `--clock-mhz` being a
/// *measurement* mode, and a no-op for every run without it (see
/// [`volamos_core::dispatch::Runtime::emulated_cycles`], which reports
/// `None` when no clock rate was configured).
///
/// Printed unconditionally rather than behind `-v`, and to stderr rather
/// than stdout. Unconditionally because a caller who passed an explicit
/// benchmarking flag asked for exactly this number, and making them pass
/// a second flag to see it would be a poor trade; to stderr because the
/// guest program's own output is on stdout and a benchmark harness
/// parsing that must not have this line spliced into it.
///
/// Reported even when the run ended in an error. A guest that crashed
/// part-way still burned the cycles it burned, and for a benchmark
/// that died half-way through, "how far did it get" is usually the
/// first question.
fn report_emulated_cycles<C: volamos_core::cpu::Cpu + 'static>(runtime: &Runtime<C>) {
    if let Some(line) = runtime
        .emulated_cycles()
        .and_then(|(cycles, clock_hz)| format_emulated_cycles(cycles, clock_hz))
    {
        eprintln!("volamos: {line}");
    }
    if let Some((cycles, _)) = runtime.emulated_cycles()
        && let Some((instructions, reads, writes)) =
            runtime.emulated_instruction_and_access_counts()
        && let Some(line) = format_emulated_work(cycles, instructions, reads, writes)
    {
        eprintln!("volamos: {line}");
    }
    if let Some(counts) = runtime.mem_timing_counts()
        && let Some(line) = format_mem_timing(counts)
    {
        eprintln!("volamos: {line}");
    }
    if let Some((counts, copy_mem_bytes)) = runtime.native_call_counts()
        && let Some(line) = format_native_calls(&counts, copy_mem_bytes)
    {
        eprintln!("volamos: {line}");
    }
}

/// How many `library/handler` entries [`format_native_calls`] names
/// individually before folding the rest into an "and N more" tail. Five
/// keeps the line readable while still naming every handler that could
/// plausibly dominate a benchmark's invisible work.
const NATIVE_CALLS_TOP_N: usize = 5;

/// Formats [`report_emulated_cycles`]' third line: how many library
/// calls were serviced by native handlers -- work that runs in zero
/// emulated cycles and is therefore invisible in the two lines above
/// (issue #109) -- naming the top handlers by call count, with the
/// `CopyMem`/`CopyMemQuick` pair's total bytes alongside, since a guest
/// `memcpy` routed through exec's `CopyMem` is the classic way a
/// benchmark's real work silently bypasses the cycle count
/// (AmigaPorts/m68k-amigaos-gcc#89 hit exactly this: a memcpy benchmark
/// "improved" 49% under volamos vs 5% on real hardware).
///
/// `None` when no library call was dispatched at all -- there is
/// nothing to report, and an all-zero line would just be noise under
/// every `--clock-mhz` run of a pure-computation guest.
fn format_native_calls(counts: &[(String, u64)], copy_mem_bytes: u64) -> Option<String> {
    if counts.is_empty() {
        return None;
    }
    let total: u64 = counts.iter().map(|(_, count)| count).sum();
    let top = counts
        .iter()
        .take(NATIVE_CALLS_TOP_N)
        .map(|(name, count)| format!("{name} x{count}"))
        .collect::<Vec<_>>()
        .join(", ");
    let more = counts.len().saturating_sub(NATIVE_CALLS_TOP_N);
    let tail = if more > 0 {
        format!(", and {more} more")
    } else {
        String::new()
    };
    // One clause for the pair's combined total, rather than a per-entry
    // annotation -- CopyMem and CopyMemQuick are separate entries, and
    // stamping the shared total on each would double-report it.
    let copied = if copy_mem_bytes > 0 {
        format!("; CopyMem/CopyMemQuick moved {copy_mem_bytes} bytes natively")
    } else {
        String::new()
    };
    let calls = if total == 1 { "call" } else { "calls" };
    Some(format!(
        "{total} native library {calls} ran in zero emulated cycles: {top}{tail}{copied}"
    ))
}

/// Formats the second report line: the work the run actually did, and the
/// two ratios that place it on the memory-intensity scale.
///
/// The ratios are the point. This runtime bills no bus wait states, so its
/// emulated time is close to real hardware for arithmetic-bound code and
/// very optimistic for bus-bound code -- measured at 1.02x to 25x against
/// cycle-paced hardware, monotonic in memory intensity (issue #105).
/// Cycles and seconds alone give a caller no way to tell which end of that
/// range a workload sits at; accesses per instruction does, from the
/// volamos run by itself, with no second runtime to compare against.
///
/// **`reads` includes instruction fetch**, which the `m68k::AddressBus`
/// methods cannot distinguish from a data read. So accesses-per-
/// instruction has a floor a little above 1.0 rather than 0, and it is the
/// margin above that floor, not the absolute value, that indicates data
/// traffic. Measured on two deliberately-opposite loops at `-O2`: a
/// byte-copy loop reads 2.67 accesses/instr, a register-only arithmetic
/// loop 1.27. The **write** count is the clean signal, carrying no fetch
/// component at all -- 819308 writes for that copy loop against 110 for
/// the arithmetic one. Both are reported rather than a single total for
/// exactly that reason.
///
/// `None` when no instruction was retired: every ratio would divide by
/// zero, and "0 instructions" is already evident from the cycle line
/// being 0 too.
fn format_emulated_work(cycles: u64, instructions: u64, reads: u64, writes: u64) -> Option<String> {
    if instructions == 0 {
        return None;
    }
    let accesses = reads.saturating_add(writes);
    let cpi = cycles as f64 / instructions as f64;
    let api = accesses as f64 / instructions as f64;
    let counts = format!(
        "{instructions} instructions, {accesses} bus accesses ({reads} read / {writes} write)"
    );
    Some(format!(
        "{counts}, {cpi:.2} cycles/instr, {api:.2} accesses/instr"
    ))
}

/// Formats `--mem-wait`'s line of [`report_emulated_cycles`]: how the
/// modeled data cache actually behaved (issue #148). The hit rate is
/// the number that explains the cycle count -- a working set that fits
/// the cache and one that doesn't produce the same instruction stream
/// and wildly different timings -- and seeing "0% hit" is also the
/// quickest way to notice that `--cpu 68020` models no data cache at
/// all, which is true of the real part.
///
/// `None` when the model saw no data access at all: nothing happened
/// worth a line, and 0/0 would print a `NaN` hit rate.
fn format_mem_timing(counts: volamos_core::memory::MemTimingCounts) -> Option<String> {
    let volamos_core::memory::MemTimingCounts {
        reads,
        fills,
        hits,
        writes,
        evictions,
        uncached_reads,
        uncached_writes,
    } = counts;
    if reads == 0 && writes == 0 {
        return None;
    }
    // The hit rate is over *lines*, which is what residency is tracked
    // per and what the charge is billed per -- not over `reads`, which
    // is per access (see `FlatMemory::mem_timing_counts`). Spelled
    // "cache lines" in the line itself so the two counts can't be
    // mistaken for the same thing.
    let lines = fills.saturating_add(hits);
    let rate = if lines == 0 {
        // Writes only (write-through, so they never consult residency):
        // there is no read hit rate to report.
        String::new()
    } else {
        format!(" ({:.1}% hit)", hits as f64 * 100.0 / lines as f64)
    };
    // Evictions are where a copyback cache's stores actually reach the
    // bus, so "N writes" alone would misleadingly suggest N bus writes.
    // Chip and slow RAM given a cost of their own (issue #580) are not in
    // the cache: their accesses are counted among `reads`/`writes` but
    // touch no line, so say how many there were or the lines look short.
    let uncached = if uncached_reads == 0 && uncached_writes == 0 {
        String::new()
    } else {
        format!(
            " -- {uncached_reads} reads and {uncached_writes} writes were cache-inhibited bus \
             accesses (chip or slow RAM)"
        )
    };
    Some(format!(
        "modeled memory: {reads} data reads touching {lines} cache lines -- {hits} hits, \
         {fills} line fills{rate} -- and {writes} writes causing {evictions} dirty-line \
         writebacks{uncached}"
    ))
}

/// Formats [`report_emulated_cycles`]' one line, split out from the
/// printing so the wording and the arithmetic are testable without
/// capturing stderr.
///
/// `None` for a non-positive clock rate. [`parse_clock_mhz`] already
/// rejects any rate that low, so this is unreachable from the CLI --
/// but this function formats whatever it is handed, and emitting a
/// silent `inf` into a benchmark log would be worse than emitting
/// nothing.
fn format_emulated_cycles(cycles: u64, clock_hz: f64) -> Option<String> {
    // `is_nan` spelled out rather than `!(clock_hz > 0.0)`: the negated
    // form covers NaN too, but only incidentally, and reads as though a
    // NaN rate were an oversight rather than a case deliberately
    // excluded here.
    if clock_hz.is_nan() || clock_hz <= 0.0 {
        return None;
    }
    let seconds = cycles as f64 / clock_hz;
    Some(format!(
        "{cycles} emulated cycles, {seconds:.6} s at {} MHz",
        clock_hz / 1_000_000.0
    ))
}

/// The translation guest console output goes through (issues #426/#427),
/// set up once by [`set_terminal_filter`]. One for the whole process,
/// not one per run, because every nested `System()` run writes to the
/// same host terminal: a parent's `SO` shift, or a sequence it left half
/// written, carries over into its child's output as it would on one
/// Amiga console.
static TERMINAL_FILTER: std::sync::OnceLock<std::sync::Mutex<volamos_core::termout::TermFilter>> =
    std::sync::OnceLock::new();

/// Resolves `--term-escapes`/`--term-charset` against the host and sets
/// up both directions (issues #426/#427): `auto` means "when the stream
/// is a terminal" -- stdout for output, stdin for input -- and for the
/// character conversion also "on a UTF-8 locale". The first call wins.
/// `Err` if a `--key`/`KEY` setting doesn't parse.
fn set_terminal_filter(opts: &Options) -> Result<(), String> {
    use std::io::IsTerminal;
    let utf8 = locale_is_utf8(|name| std::env::var(name).ok());
    let resolve = |setting, tty: bool, needs_utf8: bool| match setting {
        config::TermSetting::On => true,
        config::TermSetting::Off => false,
        config::TermSetting::Auto => tty && (utf8 || !needs_utf8),
    };
    let (stdout_tty, stdin_tty) = (io::stdout().is_terminal(), io::stdin().is_terminal());
    let filter = volamos_core::termout::TermFilter::new(
        resolve(opts.term_escapes, stdout_tty, false),
        resolve(opts.term_charset, stdout_tty, true),
    );
    let mut map = volamos_core::termin::KeyMap::default();
    for setting in &opts.keys {
        map.set(setting)
            .map_err(|e| format!("--key {setting}: {e}"))?;
    }
    volamos_core::hostterm::set_input_translation(
        resolve(opts.term_escapes, stdin_tty, false),
        resolve(opts.term_charset, stdin_tty, true),
        map,
    );
    let _ = TERMINAL_FILTER.set(std::sync::Mutex::new(filter));
    Ok(())
}

/// The program's command line (issue #449): its arguments' exact bytes,
/// except that with `--term-charset` on -- or `auto` on a UTF-8 locale,
/// which is how the shell will have encoded them, terminal or not -- an
/// argument that is UTF-8 is converted to Latin-1, the Amiga's character
/// set (a character beyond U+00FF becomes `?`). One that isn't UTF-8 is
/// passed as it is.
fn guest_command_line(opts: &Options) -> Vec<u8> {
    let convert = match opts.term_charset {
        config::TermSetting::On => true,
        config::TermSetting::Off => false,
        config::TermSetting::Auto => locale_is_utf8(|name| std::env::var(name).ok()),
    };
    let args: Vec<Vec<u8>> = opts
        .guest_args_os
        .iter()
        .map(|arg| guest_arg_bytes(arg, convert))
        .collect();
    volamos_core::dispatch::command_line(&args)
}

/// One guest argument's bytes; see [`guest_command_line`].
fn guest_arg_bytes(arg: &std::ffi::OsStr, convert: bool) -> Vec<u8> {
    match arg.to_str() {
        Some(text) if convert => volamos_core::termin::to_latin1(text),
        _ => arg.as_encoded_bytes().to_vec(),
    }
}

/// The process's filter; one that changes nothing if
/// [`set_terminal_filter`] never ran.
fn terminal_filter() -> std::sync::MutexGuard<'static, volamos_core::termout::TermFilter> {
    TERMINAL_FILTER
        .get_or_init(|| std::sync::Mutex::new(volamos_core::termout::TermFilter::new(false, false)))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Whether the locale's character set is UTF-8, by the POSIX precedence:
/// the first of `LC_ALL`, `LC_CTYPE`, `LANG` that is set and not empty.
fn locale_is_utf8(var: impl Fn(&str) -> Option<String>) -> bool {
    ["LC_ALL", "LC_CTYPE", "LANG"]
        .iter()
        .find_map(|name| var(name).filter(|value| !value.is_empty()))
        .is_some_and(|value| {
            let value = value.to_ascii_lowercase();
            value.contains("utf-8") || value.contains("utf8")
        })
}

/// The host's stdout as the guest's `Output()`, flushed after every write
/// when it is a terminal. Rust's stdout is line-buffered, so a prompt (`0> `,
/// `>>> `), which ends without a newline, would otherwise sit unseen until
/// the next line of output -- after the user has typed the command it was
/// asking for. Pipes and files stay line-buffered, except that under
/// `--timeout` a write that ends without a newline is flushed too (see
/// [`Self::flush_partial`]).
///
/// Every write also goes through [`terminal_filter`]'s translation. A
/// write always reports the guest's whole buffer as written, so
/// `Write()`'s result stays a count of Amiga bytes however long the
/// translation came out.
struct GuestStdout<'a> {
    out: io::StdoutLock<'a>,
    /// Flush after every write: stdout is a terminal.
    interactive: bool,
    /// Flush a write that leaves a partial line buffered: under
    /// `--timeout`, whose watchdog may end the process from another
    /// thread (while this lock is held), a prompt the guest is now
    /// blocked at would otherwise be lost. A complete line has already
    /// gone out through the line buffering.
    flush_partial: bool,
    scratch: Vec<u8>,
}

impl<'a> GuestStdout<'a> {
    fn new(out: io::StdoutLock<'a>, flush_partial: bool) -> Self {
        use std::io::IsTerminal;
        let interactive = io::stdout().is_terminal();
        Self {
            out,
            interactive,
            flush_partial,
            scratch: Vec::new(),
        }
    }
}

impl io::Write for GuestStdout<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut filter = terminal_filter();
        let n = if filter.is_active() {
            self.scratch.clear();
            // Only a write that may hold a request needs to know (this
            // costs a system call).
            if buf.iter().any(|&b| b == 0x9B || b == 0x1B) {
                filter.set_cursor_reports(volamos_core::hostterm::cursor_reports_readable());
            }
            filter.filter(buf, &mut self.scratch);
            // The raw input event classes the guest has set so far, which a
            // sequence split across writes may have just completed (#488).
            volamos_core::hostterm::set_raw_event_classes(filter.raw_event_classes());
            // Before the write: the terminal may answer at once.
            let requests = filter.take_requests();
            for _ in 0..requests.cursor_position {
                volamos_core::hostterm::expect_cursor_report();
            }
            for _ in 0..requests.window_status {
                volamos_core::hostterm::answer_window_status();
            }
            self.out.write_all(&self.scratch)?;
            buf.len()
        } else {
            self.out.write(buf)?
        };
        if self.interactive || (self.flush_partial && !buf.ends_with(b"\n")) {
            self.out.flush()?;
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

/// `--completions SHELL`: see [`completions`].
fn print_completions(shell: clap_complete::Shell) -> io::Result<()> {
    use io::Write;
    io::stdout().write_all(completions::script(shell).as_bytes())
}

/// `--man-page`: `volamos(1)` in roff, rendered by clap_mangen from
/// [`Cli`], so it lists the same flags and long help as `--help`.
fn print_man_page() -> io::Result<()> {
    use clap::CommandFactory;
    clap_mangen::Man::new(Cli::command()).render(&mut io::stdout())
}

/// The exit status after `--completions`/`--man-page` wrote `what`. A
/// reader that stops early (`volamos --man-page | head`) closes the pipe,
/// and that isn't a failure.
fn generated_output_status(what: &str, written: io::Result<()>) -> ExitCode {
    match written {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("volamos: couldn't write the {what}: {e}");
            ExitCode::from(RUNTIME_ERROR_EXIT_CODE)
        }
    }
}

fn main() -> ExitCode {
    // Host SIGINT -> guest SIGBREAKF_CTRL_C (Phase 3 stage 5), with
    // SIGTERM/a second SIGINT forcing immediate termination (issue
    // #151) for guests that never check for a break. Installed here,
    // once, at real CLI startup -- never from `Runtime::new` itself,
    // which would hijack the test runner's own SIGINT handling for
    // every unit test in the workspace. See
    // `volamos_core::exectask`'s module docs.
    install_host_break_handler();

    // See `split_program_boundary`'s doc: the `<program>`/`[args...]`
    // boundary has to be found by hand before clap ever runs, since
    // clap's `trailing_var_arg` alone doesn't stop it from matching a
    // recognized flag spelling (e.g. `--stack`) anywhere in the whole
    // argument list, only an unrecognized one.
    // Arguments as the OS gave them (issue #449): a guest argument may be
    // any bytes (Latin-1, say), so `std::env::args`, which panics on one
    // that isn't UTF-8, won't do. The boundary is found on lossy copies;
    // everything up to and including <program> is volamos's own and must
    // be UTF-8, and the guest's are kept exactly (see `guest_arg_bytes`).
    let os_args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let lossy = os_args.iter().map(|a| a.to_string_lossy().into_owned());
    let (before, guest_args) = split_program_boundary(lossy);
    if let Some(bad) = os_args[..before.len()]
        .iter()
        .find(|a| a.to_str().is_none())
    {
        eprintln!(
            "volamos: {} is not valid UTF-8 (a volamos argument or <program> must be; \
             only the program's own arguments may be other bytes)",
            bad.to_string_lossy()
        );
        return ExitCode::from(2);
    }
    let guest_args_os = os_args[before.len()..].to_vec();

    // -h/--help, --version, and any CLI parse error short-circuit here,
    // before ~/.volamos/.volamos are even read -- none of them are
    // relevant to those paths. On error, `ClapError::exit` prints clap's
    // own fully-formatted help/usage/error text to the right stream and
    // exits with clap's own convention: 0 for `--help`/`--version`, 2 for
    // an actual parse error.
    let mut cli = match Cli::try_parse_from(std::iter::once("volamos".to_string()).chain(before)) {
        Ok(cli) => cli,
        Err(e) => e.exit(),
    };
    if let Some(shell) = cli.completions {
        return generated_output_status("completion script", print_completions(shell));
    }
    if cli.man_page {
        return generated_output_status("man page", print_man_page());
    }
    let config_source = match (cli.config.take(), cli.no_config) {
        (Some(path), _) => config::ConfigSource::File(path),
        (None, true) => config::ConfigSource::None,
        (None, false) => config::ConfigSource::Lookup,
    };
    if cli.fpsp_emulate_old_spelling {
        eprintln!(
            "volamos: --fpsp-emulate is now called --fpsp (the old name still works) -- \
             pass --fpsp to avoid this note"
        );
    }
    cli.guest_args = guest_args;
    let workbench = cli.workbench;
    let shell = cli.shell;
    let gdbserver = cli.gdbserver;
    let timeout_on_command_line = cli.timeout.is_some();
    let gdbserver_nowait = cli.gdbserver_nowait;
    let report_json = cli.report_json.take();
    let audio_wav = cli.audio_wav.take();
    let audio_stems = cli.audio_stems.take();
    let audio_live = cli.audio;
    let profile = cli.profile.take();
    let coverage = cli.coverage.take();
    let geiger_profile = cli.geiger_profile.take();
    let geiger_rate = cli.geiger_rate.take().unwrap_or(geiger_prof::DEFAULT_RATE);
    if let Some(path) = &report_json {
        report::begin_bare(path.clone());
    }
    let (
        cli_overrides,
        sanitize,
        clock_mhz,
        cache,
        mem_wait,
        fpsp,
        stack_report,
        libraries,
        program,
        guest_args,
    ) = cli_to_raw(cli);

    let file_overrides = match config::load_from(&config_source, &program) {
        Ok(overrides) => overrides,
        Err(msg) => {
            eprintln!("volamos: {msg}");
            report::write_config_error(i32::from(RUNTIME_ERROR_EXIT_CODE), msg);
            return ExitCode::from(RUNTIME_ERROR_EXIT_CODE);
        }
    };

    // Built-in standard-volume defaults (issue #43): merged in at the
    // very bottom of the precedence chain, below every real config
    // source, so `DEFAULTS`/`VOLUMES_DIR` (from *any* of cli/cwd/
    // program-dir/global -- checked on the merged result, not any one
    // source) can still override whether/where this layer applies.
    // `built_in_defaults` does no I/O itself (see its own doc) -- the
    // directories it names are created lazily, by `Vfs`, only if the
    // guest program actually uses them.
    //
    // Captured before `cli_overrides` is consumed by the merge below --
    // this is the CLI's own `--jit`/`--no-jit` value alone, needed by
    // `resolve` to tell "explicit --jit" apart from "JIT=true only in a
    // config file" for JitSource/check_clock_mhz_jit's error message.
    let cli_jit = cli_overrides.jit;
    let base = config::merge(cli_overrides, file_overrides);
    let defaults_enabled = base.standard_volumes.unwrap_or(true);
    let volumes_dir = base.volumes_dir.clone();
    let merged = if defaults_enabled {
        config::merge(base, config::built_in_defaults(volumes_dir))
    } else {
        base
    };

    let mut opts = match resolve(
        merged,
        sanitize,
        clock_mhz,
        cache,
        mem_wait,
        fpsp,
        stack_report,
        libraries,
        cli_jit,
        program,
        guest_args,
    ) {
        Ok(opts) => opts,
        Err(msg) => {
            eprintln!("volamos: {msg}");
            report::write_config_error(i32::from(RUNTIME_ERROR_EXIT_CODE), msg);
            return ExitCode::from(RUNTIME_ERROR_EXIT_CODE);
        }
    };
    opts.report_json = report_json;
    opts.audio_wav = audio_wav;
    opts.audio_stems = audio_stems;
    opts.audio_live = audio_live;
    if let Err(msg) = check_audio(&opts) {
        eprintln!("volamos: {msg}");
        report::write_config_error(i32::from(RUNTIME_ERROR_EXIT_CODE), msg);
        return ExitCode::from(RUNTIME_ERROR_EXIT_CODE);
    }
    if audio_requested(&opts) {
        // The audio mode file, a virtual `DEVS:AudioModes/VOLAMOS`, in a
        // directory removed with the run's other temporary ones.
        match volamos_core::vfs::write_virtual_files(&[(
            volamos_core::audio::MODE_FILE_PATH,
            &volamos_core::audio::mode_file(),
        )]) {
            Ok(dir) => {
                opts.ephemeral_dirs.push(dir.root);
                opts.virtual_files = dir.files;
            }
            Err(error) => {
                let msg = format!("audio mode file: {error}");
                eprintln!("volamos: {msg}");
                report::write_config_error(i32::from(RUNTIME_ERROR_EXIT_CODE), msg);
                return ExitCode::from(RUNTIME_ERROR_EXIT_CODE);
            }
        }
    }
    opts.profile = profile;
    opts.coverage = coverage;
    opts.geiger_profile = geiger_profile;
    opts.geiger_rate = geiger_rate;
    opts.workbench = workbench;
    opts.shell = shell;
    opts.guest_args_os = guest_args_os;
    opts.gdbserver = gdbserver;
    opts.gdbserver_nowait = gdbserver_nowait;
    // A TIMEOUT from a config file is meant for ordinary runs, and no
    // flag takes it back: it must not be what keeps a program from being
    // debugged. One given with this very command is refused, in `run`.
    if gdbserver.is_some() && !timeout_on_command_line && opts.timeout.take().is_some() {
        eprintln!("volamos: gdbserver: ignoring the config file's TIMEOUT");
    }

    // Cleanup happens here, once, after `run` (and every nested
    // System()/Execute() it spawned, all sharing this same
    // `ephemeral_dirs` list) has completely finished -- not via a
    // `Drop` impl anywhere -- see `VfsConfig::lazy_volumes`'s doc for
    // why an early per-Vfs `Drop` would be actively wrong here. This
    // also has to run *before* the `std::process::exit` below: that
    // call terminates the process immediately, skipping every pending
    // destructor on the stack, so relying on a scope guard's `Drop`
    // here wouldn't fire in time.
    volamos_core::exectask::register_exit_cleanup_dirs(opts.ephemeral_dirs.clone());
    if let Some(path) = &opts.report_json {
        report::begin(path.clone(), config_json(&opts));
    }
    let result = run(&opts);
    for dir in &opts.ephemeral_dirs {
        let _ = std::fs::remove_dir_all(dir);
    }

    match result {
        Ok(code) => {
            report::write_final(host_exit_code(code), None);
            std::process::exit(host_exit_code(code));
        }
        Err(msg) => {
            eprintln!("volamos: {msg}");
            report::write_final(i32::from(RUNTIME_ERROR_EXIT_CODE), Some(msg));
            ExitCode::from(RUNTIME_ERROR_EXIT_CODE)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Issue #471: the readings a slow but running guest produces -- the
    /// phase odd, and unchanged for as many grace periods as its next
    /// limit check takes -- never count as blocked. This is the case the
    /// elapsed-time watchdog misdiagnosed: a `--sanitize` run or a debug
    /// build whose `LIMIT_CHECK_BATCH` instructions outlast the grace.
    #[test]
    fn a_guest_running_instructions_is_never_blocked_however_slow() {
        // The seed is the first reading; STALLED_READINGS - 2 more are
        // still "running", the one after that is the stall.
        let mut watch = BlockedWatch::new(7);
        for _ in 2..STALLED_READINGS {
            assert_eq!(watch.read(7), Verdict::Running);
        }
        // Past any limit check's reach the CPU has stopped: not
        // "blocked", but ended all the same (fail loudly, never hang).
        assert_eq!(watch.read(7), Verdict::Stalled);
        // Any movement starts the count over.
        let mut watch = BlockedWatch::new(7);
        for _ in 2..STALLED_READINGS {
            assert_eq!(watch.read(7), Verdict::Running);
        }
        assert_eq!(watch.read(9), Verdict::Running);
        assert_eq!(watch.read(9), Verdict::Running);
    }

    /// A run in the same host call at two consecutive readings is
    /// blocked; the seeding reading alone is not, however long the run
    /// has already been in host code before the flag was raised.
    #[test]
    fn the_same_host_call_at_two_readings_is_blocked() {
        let mut watch = BlockedWatch::new(8);
        assert_eq!(watch.read(8), Verdict::Blocked);
        // From the very start of a run, before any instruction.
        let mut watch = BlockedWatch::new(0);
        assert_eq!(watch.read(0), Verdict::Blocked);
    }

    /// A guest that calls libraries, or one that was in a host call at
    /// one reading and back in guest code (or a later host call) at the
    /// next, is making progress and is left to reach its own check.
    #[test]
    fn a_moving_phase_is_progress_whichever_side_it_lands_on() {
        let mut watch = BlockedWatch::new(2);
        // A different host call: progress.
        assert_eq!(watch.read(6), Verdict::Running);
        // Then guest code, then the same guest batch still running.
        assert_eq!(watch.read(7), Verdict::Running);
        assert_eq!(watch.read(7), Verdict::Running);
        // Then a host call that lasts: blocked at the second reading.
        assert_eq!(watch.read(8), Verdict::Running);
        assert_eq!(watch.read(8), Verdict::Blocked);
    }

    #[test]
    fn locale_is_utf8_follows_posix_precedence() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(n, _)| *n == name)
                    .map(|(_, v)| v.to_string())
            }
        };
        assert!(locale_is_utf8(env(&[("LANG", "en_GB.UTF-8")])));
        assert!(locale_is_utf8(env(&[("LC_CTYPE", "C.utf8")])));
        // LC_ALL wins over LANG; an empty one is skipped.
        assert!(!locale_is_utf8(env(&[
            ("LC_ALL", "C"),
            ("LANG", "en_GB.UTF-8")
        ])));
        assert!(locale_is_utf8(env(&[
            ("LC_ALL", ""),
            ("LANG", "en_GB.UTF-8")
        ])));
        assert!(!locale_is_utf8(env(&[("LANG", "de_DE.ISO8859-1")])));
        assert!(!locale_is_utf8(env(&[])));
    }

    fn args(items: &[&str]) -> impl Iterator<Item = String> {
        items
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>()
            .into_iter()
    }

    #[test]
    fn dir_of_a_bare_name_is_the_current_directory() {
        // `Path::new("hello").parent()` is `Some("")`, which no volume
        // root contains: PROGDIR: needs "." instead.
        assert_eq!(dir_of(Path::new("hello")), PathBuf::from("."));
        assert_eq!(dir_of(Path::new("a/hello")), PathBuf::from("a"));
        assert_eq!(dir_of(Path::new("/hello")), PathBuf::from("/"));
    }

    #[test]
    fn an_uncovered_program_directory_gets_a_volume_after_the_configured_ones() {
        let base = std::env::temp_dir().join(format!("volamos-vfscfg-{}", std::process::id()));
        let sys = base.join("sys");
        let prog_dir = base.join("progs");
        std::fs::create_dir_all(&sys).unwrap();
        std::fs::create_dir_all(&prog_dir).unwrap();
        let program = prog_dir.join("hello");
        let opts = parse_args(args(&[
            "-V",
            &format!("SYS:{}", sys.display()),
            "--cwd",
            "SYS:",
            program.to_str().unwrap(),
        ]))
        .unwrap();
        let config = vfs_config_from_opts(&opts).unwrap();
        let names: Vec<&str> = config.volumes.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["SYS", "progs"], "added last");
        assert_eq!(config.cwd, "SYS:", "an explicit --cwd is kept");
        // A program inside a configured volume adds nothing.
        let inside = sys.join("hello");
        let opts = parse_args(args(&[
            "-V",
            &format!("SYS:{}", sys.display()),
            "--cwd",
            "SYS:",
            inside.to_str().unwrap(),
        ]))
        .unwrap();
        assert_eq!(vfs_config_from_opts(&opts).unwrap().volumes.len(), 1);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn basic_program_and_guest_args() {
        let opts = parse_args(args(&["prog", "one", "two"])).unwrap();
        assert_eq!(opts.program, "prog");
        assert_eq!(opts.guest_args, vec!["one".to_string(), "two".to_string()]);
        assert!(!opts.verbose);
        assert!(opts.volumes.is_empty());
        assert!(opts.assigns.is_empty());
        assert!(opts.cwd.is_none());
        assert!(opts.auto_assign_root.is_none());
        assert!(!opts.wants_vfs());
        assert_eq!(opts.stack_size, DEFAULT_STACK_SIZE);
    }

    #[test]
    fn verbose_flag_before_program() {
        let opts = parse_args(args(&["-v", "prog"])).unwrap();
        assert!(opts.verbose);
        let opts = parse_args(args(&["--verbose", "prog"])).unwrap();
        assert!(opts.verbose);
    }

    #[test]
    fn snoop_flag_before_program() {
        let opts = parse_args(args(&["-s", "prog"])).unwrap();
        assert!(opts.snoop);
        assert!(!opts.verbose);
        let opts = parse_args(args(&["--snoop", "prog"])).unwrap();
        assert!(opts.snoop);
        let opts = parse_args(args(&["prog"])).unwrap();
        assert!(!opts.snoop);
    }

    #[test]
    fn repeated_volume_flags_accumulate() {
        let opts = parse_args(args(&[
            "-V",
            "SYS:/host/sys",
            "--volume",
            "WORK:/host/work",
            "prog",
        ]))
        .unwrap();
        assert_eq!(
            opts.volumes,
            vec![
                ("SYS".to_string(), PathBuf::from("/host/sys")),
                ("WORK".to_string(), PathBuf::from("/host/work")),
            ]
        );
        assert!(opts.wants_vfs());
    }

    #[test]
    fn volume_hostdir_may_contain_colon() {
        // Split on the FIRST ':' only -- the name can't contain ':', but
        // a host dir (rare on unix, but not impossible) could.
        let opts = parse_args(args(&["-V", "SYS:/host/weird:dir", "prog"])).unwrap();
        assert_eq!(
            opts.volumes,
            vec![("SYS".to_string(), PathBuf::from("/host/weird:dir"))]
        );
    }

    #[test]
    fn assign_with_single_target() {
        let opts = parse_args(args(&["-a", "LIBS:SYS:libs", "prog"])).unwrap();
        assert_eq!(
            opts.assigns,
            vec![("LIBS".to_string(), vec!["SYS:libs".to_string()])]
        );
    }

    #[test]
    fn assign_with_multiple_plus_separated_targets() {
        let opts = parse_args(args(&["-a", "LIBS:SYS:libsA+SYS:libsB", "prog"])).unwrap();
        assert_eq!(
            opts.assigns,
            vec![(
                "LIBS".to_string(),
                vec!["SYS:libsA".to_string(), "SYS:libsB".to_string()]
            )]
        );
    }

    #[test]
    fn repeated_assign_flags_accumulate() {
        let opts = parse_args(args(&[
            "-a",
            "LIBS:SYS:libs",
            "--assign",
            "FONTS:SYS:fonts",
            "prog",
        ]))
        .unwrap();
        assert_eq!(
            opts.assigns,
            vec![
                ("LIBS".to_string(), vec!["SYS:libs".to_string()]),
                ("FONTS".to_string(), vec!["SYS:fonts".to_string()]),
            ]
        );
    }

    #[test]
    fn cwd_flag_sets_explicit_cwd() {
        let opts = parse_args(args(&["--cwd", "SYS:work", "prog"])).unwrap();
        assert_eq!(opts.cwd.as_deref(), Some("SYS:work"));
        assert!(opts.wants_vfs());
    }

    #[test]
    fn auto_assign_flag_sets_root() {
        let opts = parse_args(args(&["--auto-assign", "/host/auto", "prog"])).unwrap();
        assert_eq!(opts.auto_assign_root, Some(PathBuf::from("/host/auto")));
        assert!(opts.wants_vfs());
    }

    #[test]
    fn missing_colon_in_volume_is_an_error() {
        let err = parse_args(args(&["-V", "SYS", "prog"])).unwrap_err();
        assert!(err.contains("NAME:VALUE"), "unexpected message: {err}");
    }

    #[test]
    fn missing_colon_in_assign_is_an_error() {
        let err = parse_args(args(&["-a", "LIBS", "prog"])).unwrap_err();
        assert!(err.contains("NAME:VALUE"), "unexpected message: {err}");
    }

    #[test]
    fn empty_name_before_colon_is_an_error() {
        let err = parse_args(args(&["-V", ":noname", "prog"])).unwrap_err();
        assert!(err.contains("NAME:VALUE"), "unexpected message: {err}");
    }

    #[test]
    fn volume_missing_value_is_an_error() {
        let err = parse_args(args(&["-V"])).unwrap_err();
        assert!(
            err.contains("--volume") && err.contains("value is required"),
            "unexpected message: {err}"
        );
    }

    #[test]
    fn assign_missing_value_is_an_error() {
        let err = parse_args(args(&["-a"])).unwrap_err();
        assert!(
            err.contains("--assign") && err.contains("value is required"),
            "unexpected message: {err}"
        );
    }

    #[test]
    fn cwd_missing_value_is_an_error() {
        let err = parse_args(args(&["--cwd"])).unwrap_err();
        assert!(
            err.contains("--cwd") && err.contains("value is required"),
            "unexpected message: {err}"
        );
    }

    #[test]
    fn auto_assign_missing_value_is_an_error() {
        let err = parse_args(args(&["--auto-assign"])).unwrap_err();
        assert!(
            err.contains("--auto-assign") && err.contains("value is required"),
            "unexpected message: {err}"
        );
    }

    #[test]
    fn flags_after_program_go_to_guest_args_not_the_parser() {
        // Anything after the first non-flag positional is the guest
        // program's own argv, even if it looks like one of our flags.
        let opts = parse_args(args(&["prog", "-v", "-V", "SYS:foo", "--cwd", "x"])).unwrap();
        assert_eq!(opts.program, "prog");
        assert_eq!(
            opts.guest_args,
            vec![
                "-v".to_string(),
                "-V".to_string(),
                "SYS:foo".to_string(),
                "--cwd".to_string(),
                "x".to_string(),
            ]
        );
        assert!(!opts.verbose);
        assert!(opts.volumes.is_empty());
    }

    #[test]
    fn missing_program_is_an_error() {
        let err = parse_args(args(&["-v"])).unwrap_err();
        assert!(
            err.contains("<program>") && err.contains("required"),
            "unexpected message: {err}"
        );
    }

    #[test]
    fn help_flag_returns_empty_error() {
        let err = parse_args(args(&["-h"])).unwrap_err();
        assert_eq!(err, "");
        let err = parse_args(args(&["--help"])).unwrap_err();
        assert_eq!(err, "");
    }

    // --- default_cwd ---

    #[test]
    fn default_cwd_prefers_explicit_cwd() {
        let opts = parse_args(args(&["--cwd", "SYS:work", "-V", "OTHER:/x", "prog"])).unwrap();
        assert_eq!(default_cwd(&opts), "SYS:work");
    }

    #[test]
    fn default_cwd_falls_back_to_first_volume() {
        let opts = parse_args(args(&[
            "-V",
            "SYS:/host/sys",
            "-V",
            "WORK:/host/work",
            "prog",
        ]))
        .unwrap();
        assert_eq!(default_cwd(&opts), "SYS:");
    }

    #[test]
    fn default_cwd_falls_back_to_first_assign_when_no_volume() {
        let opts = parse_args(args(&["-a", "LIBS:SYS:libs", "prog"])).unwrap();
        assert_eq!(default_cwd(&opts), "LIBS:");
    }

    #[test]
    fn default_cwd_falls_back_to_root_when_only_auto_assign() {
        let opts = parse_args(args(&["--auto-assign", "/host/auto", "prog"])).unwrap();
        assert_eq!(default_cwd(&opts), "root:");
    }

    // --- --stack / --ram / parse_byte_size ---

    #[test]
    fn parse_byte_size_plain_bytes() {
        assert_eq!(parse_byte_size("--stack", "65536").unwrap(), 65536);
        assert_eq!(parse_byte_size("--stack", "0").unwrap(), 0);
    }

    #[test]
    fn parse_byte_size_kib_suffix() {
        assert_eq!(parse_byte_size("--stack", "64K").unwrap(), 64 * 1024);
        assert_eq!(parse_byte_size("--stack", "64k").unwrap(), 64 * 1024);
    }

    #[test]
    fn parse_byte_size_mib_suffix() {
        assert_eq!(parse_byte_size("--ram", "1M").unwrap(), 1024 * 1024);
        assert_eq!(parse_byte_size("--ram", "2m").unwrap(), 2 * 1024 * 1024);
    }

    #[test]
    fn parse_byte_size_rejects_garbage() {
        assert!(parse_byte_size("--stack", "").is_err());
        assert!(parse_byte_size("--stack", "abc").is_err());
        assert!(parse_byte_size("--stack", "4KB").is_err());
        assert!(parse_byte_size("--stack", "-1").is_err());
        assert!(parse_byte_size("--stack", "1.5K").is_err());
    }

    #[test]
    fn parse_byte_size_rejects_overflow() {
        assert!(parse_byte_size("--ram", "4294967295M").is_err());
    }

    #[test]
    fn parse_byte_size_error_names_the_flag() {
        let err = parse_byte_size("--ram", "abc").unwrap_err();
        assert!(err.contains("--ram"), "unexpected message: {err}");
    }

    #[test]
    fn stack_flag_sets_stack_size() {
        let opts = parse_args(args(&["--stack", "8192", "prog"])).unwrap();
        assert_eq!(opts.stack_size, 8192);
    }

    #[test]
    fn stack_flag_accepts_suffixes() {
        let opts = parse_args(args(&["--stack", "256K", "prog"])).unwrap();
        assert_eq!(opts.stack_size, 256 * 1024);
    }

    #[test]
    fn stack_missing_value_is_an_error() {
        let err = parse_args(args(&["--stack"])).unwrap_err();
        assert!(
            err.contains("--stack") && err.contains("value is required"),
            "unexpected message: {err}"
        );
    }

    #[test]
    fn stack_invalid_value_is_an_error() {
        let err = parse_args(args(&["--stack", "notanumber", "prog"])).unwrap_err();
        assert!(err.contains("--stack"), "unexpected message: {err}");
    }

    #[test]
    fn default_stack_size_used_when_flag_absent() {
        let opts = parse_args(args(&["prog"])).unwrap();
        assert_eq!(opts.stack_size, DEFAULT_STACK_SIZE);
    }

    // --- --ram ---

    #[test]
    fn ram_flag_sets_ram_size() {
        let opts = parse_args(args(&["--ram", "2M", "prog"])).unwrap();
        assert_eq!(opts.ram_size, 2 * 1024 * 1024);
    }

    #[test]
    fn ram_missing_value_is_an_error() {
        let err = parse_args(args(&["--ram"])).unwrap_err();
        assert!(
            err.contains("--ram") && err.contains("value is required"),
            "unexpected message: {err}"
        );
    }

    #[test]
    fn ram_invalid_value_is_an_error() {
        let err = parse_args(args(&["--ram", "notanumber", "prog"])).unwrap_err();
        assert!(err.contains("--ram"), "unexpected message: {err}");
    }

    // --- memory layout (issue #332) ---

    fn regions(opts: &Options) -> Vec<(&'static str, u32, u32)> {
        opts.layout
            .regions()
            .iter()
            .map(|r| (r.kind.name(), r.base, r.size))
            .collect()
    }

    #[test]
    fn default_layout_follows_the_cpus_address_bus() {
        const MIB: u32 = 1024 * 1024;
        // 24-bit: chip + Zorro II abut (primary segment), slow on its own.
        let opts = parse_args(args(&["prog"])).unwrap();
        assert_eq!(
            regions(&opts),
            [
                ("chip", 0, 2 * MIB),
                ("fast", 0x20_0000, 8 * MIB),
                ("slow", 0xC0_0000, MIB + MIB / 2)
            ]
        );
        assert_eq!(
            opts.ram_size,
            10 * MIB,
            "primary segment: where the stack lives"
        );
        // 32-bit: CPU-board RAM instead of slow RAM.
        let opts = parse_args(args(&["--cpu", "68020", "prog"])).unwrap();
        assert_eq!(
            regions(&opts),
            [
                ("chip", 0, 2 * MIB),
                ("fast", 0x20_0000, 8 * MIB),
                ("accel", 0x0800_0000, 64 * MIB)
            ]
        );
    }

    #[test]
    fn ram_flag_keeps_its_legacy_single_range_meaning() {
        let opts = parse_args(args(&["--ram", "16M", "prog"])).unwrap();
        assert_eq!(opts.ram_size, 16 * 1024 * 1024);
        assert_eq!(opts.layout.regions().len(), 2, "chip + one block");
        assert!(opts.layout.is_contiguous_from_zero());
    }

    #[test]
    fn region_flags_override_only_the_classes_named() {
        const MIB: u32 = 1024 * 1024;
        let opts = parse_args(args(&["--fast", "4M", "--slow", "0", "prog"])).unwrap();
        assert_eq!(
            regions(&opts),
            [("chip", 0, 2 * MIB), ("fast", 0x20_0000, 4 * MIB)]
        );
        let opts = parse_args(args(&[
            "--cpu", "68030", "--z3", "32M", "--accel", "0", "prog",
        ]))
        .unwrap();
        assert_eq!(
            regions(&opts),
            [
                ("chip", 0, 2 * MIB),
                ("fast", 0x20_0000, 8 * MIB),
                ("z3", 0x1000_0000, 32 * MIB)
            ]
        );
    }

    #[test]
    fn guest_memory_carries_the_cpus_address_mask_on_every_construction_path() {
        use volamos_core::AddressSpace;
        use volamos_core::memmap::MemoryLayout;
        let layout = MemoryLayout::legacy_exact(0x4_0000);
        for (cpu, masked) in [
            (CpuType::M68000, true),
            (CpuType::M68010, true),
            (CpuType::M68020, false),
            (CpuType::M68040, false),
        ] {
            let mut mem = new_guest_memory(&layout, cpu);
            mem.write_u32(0x1000, 0x1234_5678);
            let seen = mem.read_u32(0xAB00_1000);
            assert_eq!(seen == 0x1234_5678, masked, "{cpu:?}");
        }
    }

    #[test]
    fn a_bad_region_size_names_the_flag_the_user_typed() {
        for flag in ["--chip", "--fast", "--slow", "--accel", "--z3"] {
            let err = parse_args(args(&[flag, "12Q", "prog"])).unwrap_err();
            assert!(err.contains(flag), "{flag}: {err}");
        }
    }

    #[test]
    fn region_flags_and_ram_cannot_be_mixed() {
        let err = parse_args(args(&["--ram", "8M", "--fast", "4M", "prog"])).unwrap_err();
        assert!(err.contains("--ram") && err.contains("--fast"), "{err}");
    }

    #[test]
    fn a_24_bit_cpu_refuses_ram_its_bus_cannot_reach() {
        let err = parse_args(args(&["--z3", "32M", "prog"])).unwrap_err();
        assert!(err.contains("24-bit address bus"), "{err}");
        let err = parse_args(args(&["--accel", "16M", "prog"])).unwrap_err();
        assert!(err.contains("24-bit address bus"), "{err}");
        // The same on a 32-bit CPU is fine.
        assert!(parse_args(args(&["--cpu", "68020", "--z3", "32M", "prog"])).is_ok());
    }

    #[test]
    fn invalid_region_sizes_are_reported_not_clamped() {
        // Past the Zorro II window ($9FFFFF).
        let err = parse_args(args(&["--fast", "9M", "prog"])).unwrap_err();
        assert!(err.contains("invalid memory layout"), "{err}");
        let err = parse_args(args(&["--chip", "4M", "prog"])).unwrap_err();
        assert!(err.contains("chip"), "{err}");
    }

    #[test]
    fn sanitize_keeps_the_whole_memory_map() {
        // The shadow map covers every RAM segment, so --sanitize neither
        // drops the default's slow/CPU-board RAM nor refuses it when
        // asked for explicitly.
        const MIB: u32 = 1024 * 1024;
        let plain = parse_args(args(&["prog"])).unwrap();
        let sanitized = parse_args(args(&["--sanitize", "prog"])).unwrap();
        assert_eq!(regions(&plain), regions(&sanitized));
        assert!(regions(&sanitized).iter().any(|r| r.0 == "slow"));
        let opts = parse_args(args(&["--sanitize", "--slow", "512K", "prog"])).unwrap();
        assert!(regions(&opts).contains(&("slow", 0xC0_0000, MIB / 2)));
        let opts = parse_args(args(&["--sanitize", "--cpu", "68020", "prog"])).unwrap();
        assert!(regions(&opts).iter().any(|r| r.0 == "accel"));
    }

    // --- check_ram_fits ---

    #[test]
    fn check_ram_fits_accepts_when_there_is_room() {
        assert!(check_ram_fits(0x1000, 0x1000, 16 * 1024 * 1024).is_ok());
    }

    #[test]
    fn check_ram_fits_rejects_when_stack_leaves_no_heap_room() {
        let err = check_ram_fits(0x1000, 0x1000, 0x2000).unwrap_err();
        assert!(err.contains("--stack"), "unexpected message: {err}");
        assert!(err.contains("--ram"), "unexpected message: {err}");
    }

    #[test]
    fn check_ram_fits_rejects_on_overflowing_sum() {
        assert!(check_ram_fits(u32::MAX, u32::MAX, u32::MAX).is_err());
    }

    #[test]
    fn the_24_bit_default_layout_fits_a_68000_bus_and_the_32_bit_one_does_not() {
        // Issue #98/#332: the default layout has to be one the CPU can
        // actually address, or the default configuration is broken.
        let l24 = volamos_core::memmap::MemoryLayout::default_for_address_bits(24);
        assert!(l24.check_address_bits(24).is_ok());
        assert!(l24.highest_end() <= addressable_bytes(CpuType::M68000));
        let l32 = volamos_core::memmap::MemoryLayout::default_for_address_bits(32);
        assert!(l32.check_address_bits(24).is_err());
        assert!(l32.highest_end() <= addressable_bytes(CpuType::M68020));
        // --ram's legacy path still checks against the bus.
        assert!(check_ram_addressable(16 * 1024 * 1024, CpuType::M68000).is_ok());
    }

    #[test]
    fn check_ram_addressable_rejects_over_16m_on_a_24_bit_cpu() {
        // One byte over is enough: the guest stack sits at the top of
        // the address space, so this is not a "close enough" situation.
        for cpu in [CpuType::M68000, CpuType::M68010] {
            let err = check_ram_addressable(16 * 1024 * 1024 + 1, cpu).unwrap_err();
            assert!(err.contains("24-bit address bus"), "{err}");
            assert!(err.contains(cpu_model_name(cpu)), "{err}");
            assert!(err.contains("--cpu 68020"), "{err}");
        }
    }

    #[test]
    fn check_ram_addressable_accepts_any_size_on_a_32_bit_cpu() {
        for cpu in [
            CpuType::M68020,
            CpuType::M68EC020,
            CpuType::M68030,
            CpuType::M68EC030,
            CpuType::M68040,
            CpuType::M68EC040,
            CpuType::M68LC040,
            CpuType::M68060,
            CpuType::SCC68070,
        ] {
            assert!(
                check_ram_addressable(u32::MAX, cpu).is_ok(),
                "{} should take any u32 address space",
                cpu_model_name(cpu)
            );
        }
    }

    #[test]
    fn cpu_model_name_round_trips_through_parse_cpu_type() {
        // Keeps the diagnostic spelling honest: whatever name an error
        // message shows has to be a name the user could have typed.
        for cpu in [
            CpuType::M68000,
            CpuType::M68010,
            CpuType::M68020,
            CpuType::M68EC020,
            CpuType::M68030,
            CpuType::M68EC030,
            CpuType::M68040,
            CpuType::M68EC040,
            CpuType::M68LC040,
            CpuType::M68060,
            CpuType::SCC68070,
        ] {
            assert_eq!(parse_cpu_type(cpu_model_name(cpu)), Ok(cpu));
        }
    }

    #[test]
    fn default_cpu_is_68000_with_no_fpu() {
        let opts = parse_args(args(&["prog"])).unwrap();
        assert_eq!(opts.cpu_type, CpuType::M68000);
        assert!(!opts.fpu);
    }

    #[test]
    fn cpu_flag_parses_every_documented_model() {
        let cases: &[(&str, CpuType)] = &[
            ("68000", CpuType::M68000),
            ("68010", CpuType::M68010),
            ("68020", CpuType::M68020),
            ("68EC020", CpuType::M68EC020),
            ("68030", CpuType::M68030),
            ("68ec030", CpuType::M68EC030),
            ("68040", CpuType::M68040),
            ("68ec040", CpuType::M68EC040),
            ("68lc040", CpuType::M68LC040),
            ("68060", CpuType::M68060),
            ("scc68070", CpuType::SCC68070),
        ];
        for (name, expected) in cases {
            let opts = parse_args(args(&["--cpu", name, "prog"])).unwrap();
            assert_eq!(opts.cpu_type, *expected, "--cpu {name}");
        }
    }

    #[test]
    fn cpu_flag_with_an_unknown_model_is_an_error() {
        let err = parse_args(args(&["--cpu", "68080", "prog"])).unwrap_err();
        assert!(err.contains("--cpu"), "unexpected message: {err}");
    }

    #[test]
    fn cpu_missing_value_is_an_error() {
        let err = parse_args(args(&["--cpu"])).unwrap_err();
        assert!(
            err.contains("--cpu") && err.contains("value is required"),
            "unexpected message: {err}"
        );
    }

    #[test]
    fn fpu_flag_enables_fpu() {
        let opts = parse_args(args(&["--fpu", "prog"])).unwrap();
        assert!(opts.fpu);
    }

    #[test]
    fn no_fpu_flag_after_fpu_wins() {
        // Last flag wins, same convention as every other boolean flag
        // here (e.g. -v doesn't have an "un-verbose" counterpart to
        // test this against, but the parse loop's plain assignment
        // makes this the natural, unsurprising behavior either way).
        let opts = parse_args(args(&["--fpu", "--no-fpu", "prog"])).unwrap();
        assert!(!opts.fpu);
    }

    #[test]
    fn fpu_flag_after_no_fpu_wins() {
        // The other direction of "last wins" -- clap's `overrides_with`
        // on both sides of the pair (see `Cli::fpu`/`Cli::no_fpu`) has to
        // actually behave symmetrically, not just suppress an earlier
        // `--fpu` when `--no-fpu` comes second.
        let opts = parse_args(args(&["--no-fpu", "--fpu", "prog"])).unwrap();
        assert!(opts.fpu);
    }

    // --- resolve_cpu_and_fpu (issues #167/#174) ---

    #[test]
    fn cpu_68040_with_explicit_no_fpu_substitutes_68ec040() {
        let opts = parse_args(args(&["--cpu", "68040", "--no-fpu", "prog"])).unwrap();
        assert_eq!(opts.cpu_type, CpuType::M68EC040);
        assert!(!opts.fpu);
        assert!(opts.cpu_fpu_substituted);
    }

    #[test]
    fn cpu_68040_with_explicit_fpu_is_accepted_as_a_no_op() {
        // --cpu 68040 always has its FPU; explicitly asking for it is
        // a harmless no-op, not a contradiction needing substitution.
        let opts = parse_args(args(&["--cpu", "68040", "--fpu", "prog"])).unwrap();
        assert_eq!(opts.cpu_type, CpuType::M68040);
        assert!(opts.fpu);
        assert!(!opts.cpu_fpu_substituted);
    }

    #[test]
    fn cpu_68040_with_neither_fpu_flag_defaults_to_fpu_present() {
        // Issues #167/#174: the full 68040 always has its on-die FPU on
        // real hardware, so a plain --cpu 68040 resolves fpu to true --
        // not the global false default -- and is NOT mistaken for an
        // explicit --no-fpu (no substitution).
        let opts = parse_args(args(&["--cpu", "68040", "prog"])).unwrap();
        assert_eq!(opts.cpu_type, CpuType::M68040);
        assert!(opts.fpu);
        assert!(!opts.cpu_fpu_substituted);
    }

    #[test]
    fn cpu_68060_with_neither_fpu_flag_defaults_to_fpu_present() {
        // Issue #174's exact report: a plain --cpu 68060 used to
        // inherit the global fpu=false default and run as an FPU-less
        // 68060 (unlike --cpu 68040, where the m68k crate ignores
        // fpu_present) -- an ordinary -m68020-60 -m68881 binary died on
        // its first FPU instruction unless --fpu was spelled out. The
        // full 68060 always has its on-die FPU on real hardware, so a
        // plain --cpu 68060 must mean exactly that.
        let opts = parse_args(args(&["--cpu", "68060", "prog"])).unwrap();
        assert_eq!(opts.cpu_type, CpuType::M68060);
        assert!(opts.fpu);
        assert!(!opts.cpu_fpu_substituted);
    }

    #[test]
    fn cpu_68ec040_with_no_fpu_is_accepted_without_substitution() {
        // Already the real FPU-less model -- nothing to substitute, and
        // no FPU-present default either (EC/LC models have no FPU).
        let opts = parse_args(args(&["--cpu", "68ec040", "--no-fpu", "prog"])).unwrap();
        assert_eq!(opts.cpu_type, CpuType::M68EC040);
        assert!(!opts.fpu);
        assert!(!opts.cpu_fpu_substituted);
    }

    #[test]
    fn cpu_68060_with_explicit_no_fpu_keeps_the_fpu_less_68060() {
        // An explicit --cpu 68060 --no-fpu stays the FPU-less
        // 68LC060/68EC060 (the m68k crate models it directly through
        // fpu_present, unlike the 68040) -- fpu resolves false, no
        // substitution (there's no separate CpuType to substitute to),
        // and exec's default trap code keeps it failing
        // cleanly.
        let opts = parse_args(args(&["--cpu", "68060", "--no-fpu", "prog"])).unwrap();
        assert_eq!(opts.cpu_type, CpuType::M68060);
        assert!(!opts.fpu);
        assert!(!opts.cpu_fpu_substituted);
    }

    #[test]
    fn resolve_cpu_and_fpu_keeps_the_false_default_for_every_other_model() {
        assert_eq!(
            resolve_cpu_and_fpu(None, None),
            (CpuType::M68000, false, false)
        );
        assert_eq!(
            resolve_cpu_and_fpu(Some(CpuType::M68000), Some(false)),
            (CpuType::M68000, false, false)
        );
        assert_eq!(
            resolve_cpu_and_fpu(Some(CpuType::M68020), None),
            (CpuType::M68020, false, false)
        );
        assert_eq!(
            resolve_cpu_and_fpu(Some(CpuType::M68030), Some(true)),
            (CpuType::M68030, true, false)
        );
        assert_eq!(
            resolve_cpu_and_fpu(Some(CpuType::M68EC040), None),
            (CpuType::M68EC040, false, false)
        );
        assert_eq!(
            resolve_cpu_and_fpu(Some(CpuType::M68EC040), Some(false)),
            (CpuType::M68EC040, false, false)
        );
        assert_eq!(
            resolve_cpu_and_fpu(Some(CpuType::M68LC040), Some(false)),
            (CpuType::M68LC040, false, false)
        );
    }

    // --- clap migration: new coverage for behavior the hand-rolled
    // parser couldn't exercise (unknown-flag handling) or that's worth
    // pinning explicitly now that clap, not a hand-written match, is
    // responsible for it ---

    #[test]
    fn unknown_flag_before_program_is_an_error() {
        // Intentional behavior change from the old hand-rolled parser,
        // which silently treated any unrecognized token (even one
        // spelled like a flag) as <program> -- see this module's doc.
        let err = parse_args(args(&["--typo", "prog"])).unwrap_err();
        assert!(!err.is_empty());
        assert!(err.contains("--typo"), "unexpected message: {err}");
    }

    #[test]
    fn flags_after_program_reach_the_guest_untouched_even_when_recognized() {
        // `volamos prog -v --stack` must NOT have --stack re-parsed as
        // this CLI's own --stack flag (which would then fail with
        // "missing SIZE") -- everything after <program> is the guest's
        // own argv, verbatim, regardless of whether it happens to look
        // like one of volamos's own flags. This is the specific case
        // `split_program_boundary` exists to get right where clap's own
        // `trailing_var_arg` alone does not (see that function's doc).
        let opts = parse_args(args(&["prog", "-v", "--stack"])).unwrap();
        assert_eq!(opts.program, "prog");
        assert_eq!(
            opts.guest_args,
            vec!["-v".to_string(), "--stack".to_string()]
        );
        assert!(!opts.verbose);
        assert_eq!(opts.stack_size, DEFAULT_STACK_SIZE);
    }

    #[test]
    fn double_dash_escape_marks_the_next_token_as_program() {
        // clap's own unknown-flag error recommends `-- --foo` for a
        // flag-like value, so the boundary scan must honor the escape:
        // the token right after `--` is <program> even when it starts
        // with `-`, and every later token is a guest arg. Regression
        // test: an earlier version of `split_program_boundary` pushed
        // the dash-leading program into the "before" half and mistook
        // the first real guest arg for <program>, silently dropping it
        // from the guest's argv.
        let opts = parse_args(args(&["--", "-dashed-prog", "one", "two"])).unwrap();
        assert_eq!(opts.program, "-dashed-prog");
        assert_eq!(opts.guest_args, vec!["one".to_string(), "two".to_string()]);

        // Flags before the escape still parse as volamos's own.
        let opts = parse_args(args(&["-v", "--", "-dashed-prog", "one"])).unwrap();
        assert!(opts.verbose);
        assert_eq!(opts.program, "-dashed-prog");
        assert_eq!(opts.guest_args, vec!["one".to_string()]);
    }

    // --- --mem-wait (issue #148) ---

    /// The cost of all memory, in clocks at `mhz`, as `(read, write)`.
    fn base_clocks(spec: &MemWaitSpec, mhz: Option<f64>) -> (f64, f64) {
        let base = spec.in_clocks(mhz).base;
        (base.read_line_clocks, base.write_clocks)
    }

    /// A whole-memory spec in clocks, with no class of its own.
    fn clocks_spec(read: f64, write: f64) -> MemWaitSpec {
        MemWaitSpec {
            base: MemWaitCostSpec::clocks(read, write),
            regions: Vec::new(),
        }
    }

    #[test]
    fn mem_wait_presets_are_the_measured_a3640_numbers() {
        // The provenance matters more than the values: these come from
        // Copperline's accelprobe on a real A4000 + 25 MHz A3640, cited
        // in issue #148. If they're ever recalibrated, this test is the
        // place that records what they were.
        // Times, converted at the clock they were measured at: 25 MHz.
        let at_25 = |name| parse_mem_wait(name).map(|spec| base_clocks(&spec, Some(25.0)));
        assert_eq!(at_25("a3640"), Ok((32.6, 9.2)));
        assert_eq!(at_25("zorro3"), Ok((53.3, 13.1)));
        assert_eq!(at_25("chip"), Ok((85.4, 21.4)));
    }

    #[test]
    fn mem_wait_presets_are_times_so_they_follow_clock_mhz_579() {
        // Bus-bound memory costs the same time at any CPU clock, so the
        // same line is twice the clocks at twice the speed (and half at
        // half).
        let a3640 = parse_mem_wait("a3640").expect("preset");
        assert_eq!(base_clocks(&a3640, Some(25.0)), (32.6, 9.2));
        assert_eq!(base_clocks(&a3640, Some(50.0)), (65.2, 18.4));
        assert_eq!(base_clocks(&a3640, Some(12.5)), (16.3, 4.6));
        // What you type is clocks, and stays clocks.
        let own = parse_mem_wait("32.6,9.2").expect("numbers");
        assert_eq!(base_clocks(&own, Some(50.0)), (32.6, 9.2));
        assert_eq!(base_clocks(&own, None), (32.6, 9.2));
    }

    #[test]
    fn mem_wait_presets_for_a_cards_own_ram_are_clocks_at_any_speed_581() {
        // Synchronous with the CPU, unlike everything on a bus: a card
        // clocked differently pays the same clocks for a line.
        for (name, costs) in [("b1260", (15.8, 12.75)), ("bfg9060", (13.15, 9.1))] {
            let spec = parse_mem_wait(name).expect(name);
            for mhz in [50.0, 66.0] {
                assert_eq!(base_clocks(&spec, Some(mhz)), costs, "{name} at {mhz} MHz");
            }
        }
        // As a class, beside slower memory that does follow the clock.
        let m = model("a3640,accel=b1260,chip=b1260-chip", 50.0);
        assert_eq!((m.base.read_line_clocks, m.base.write_clocks), (65.2, 18.4));
        let cost = |kind| {
            let r = m.region(kind).expect("given");
            (r.costs.read_line_clocks, r.costs.write_clocks, r.cached)
        };
        assert_eq!(cost(RegionKind::Accelerator), (15.8, 12.75, true));
        assert_eq!(
            cost(RegionKind::Chip),
            (42.75, 34.0, false),
            "855 and 680 ns"
        );
        assert!(parse_mem_wait("chip=b1260").is_err());
        assert!(parse_mem_wait("b1260-chip").is_err());
    }

    #[test]
    fn mem_wait_preset_reaches_the_options_in_clocks_at_the_given_clock_579() {
        let opts = |mhz: &str| {
            parse_args(
                ["--clock-mhz", mhz, "--mem-wait", "chip", "prog"]
                    .iter()
                    .map(|s| s.to_string()),
            )
            .expect("parses")
            .mem_wait
        };
        let base = |model: Option<MemWaitModel>| {
            let base = model.expect("--mem-wait given").base;
            (base.read_line_clocks, base.write_clocks)
        };
        assert_eq!(base(opts("25")), (85.4, 21.4));
        assert_eq!(base(opts("50")), (170.8, 42.8));
    }

    #[test]
    fn mem_wait_accepts_nanoseconds_for_all_memory_too_581() {
        // What the probe prints is nanoseconds, so it can be pasted as it is.
        let m = model("1304ns,368ns,chip=1134ns/568ns", 50.0);
        assert_eq!((m.base.read_line_clocks, m.base.write_clocks), (65.2, 18.4));
        assert_eq!(
            m.region(RegionKind::Chip).map(|r| r.costs.read_line_clocks),
            Some(56.7)
        );
        let one = model("1304ns", 25.0);
        assert_eq!(
            (one.base.read_line_clocks, one.base.write_clocks),
            (32.6, 32.6)
        );
        assert!(
            parse_mem_wait("1304 ns,368ns").is_ok(),
            "space before the suffix"
        );
        assert!(parse_mem_wait("-5ns").is_err());
    }

    #[test]
    fn mem_wait_accepts_explicit_clocks() {
        let clocks = |read, write| Ok(clocks_spec(read, write));
        assert_eq!(parse_mem_wait("32.6,9.2"), clocks(32.6, 9.2));
        assert_eq!(
            parse_mem_wait("8"),
            clocks(8.0, 8.0),
            "one value covers both"
        );
        assert_eq!(
            parse_mem_wait(" 12 , 4 "),
            clocks(12.0, 4.0),
            "spaces ignored"
        );
        assert_eq!(
            parse_mem_wait("0"),
            clocks(0.0, 0.0),
            "zero models the cache without charging, for hit-rate-only runs"
        );
    }

    // --- per-class costs (issue #580) ---

    fn model(spec: &str, mhz: f64) -> MemWaitModel {
        parse_mem_wait(spec).expect(spec).in_clocks(Some(mhz))
    }

    #[test]
    fn mem_wait_classes_follow_the_cost_of_all_memory_580() {
        let m = model("a3640,chip=1130ns", 25.0);
        assert_eq!(
            (m.base.read_line_clocks, m.base.write_clocks),
            (32.6, 9.2),
            "the rest is as it was"
        );
        let chip = m.region(RegionKind::Chip).expect("chip given");
        assert!(!chip.cached, "chip RAM is cache-inhibited");
        assert_eq!(
            (chip.costs.read_line_clocks, chip.costs.write_clocks),
            (28.25, 28.25),
            "1130 ns is 28.25 clocks at 25 MHz, and one figure is both"
        );
        for other in [RegionKind::Slow, RegionKind::Fast, RegionKind::Zorro3] {
            assert_eq!(m.region(other), None, "{other:?}");
        }
    }

    #[test]
    fn mem_wait_costs_a_class_in_clocks_nanoseconds_or_a_preset_580() {
        let m = model("0,fast=32.6/9.2,accel=zorro3,slow=100ns/50ns,z3=20/5", 50.0);
        let cost = |kind| {
            let r = m.region(kind).expect("given");
            (r.costs.read_line_clocks, r.costs.write_clocks, r.cached)
        };
        assert_eq!(cost(RegionKind::Fast), (32.6, 9.2, true), "clocks as typed");
        assert_eq!(
            cost(RegionKind::Accelerator),
            (106.6, 26.2, true),
            "a preset is a time: 2132 and 524 ns at 50 MHz"
        );
        assert_eq!(
            cost(RegionKind::Slow),
            (5.0, 2.5, false),
            "ns converted, and slow is cache-inhibited"
        );
        assert_eq!(cost(RegionKind::Zorro3), (20.0, 5.0, true));
    }

    #[test]
    fn mem_wait_can_cost_only_the_classes_580() {
        // No cost for the rest: the cache is modeled, everything else free.
        let m = model("chip=1130ns", 25.0);
        assert_eq!((m.base.read_line_clocks, m.base.write_clocks), (0.0, 0.0));
        assert!(m.region(RegionKind::Chip).is_some());
    }

    #[test]
    fn mem_wait_refuses_a_line_fill_preset_for_a_cache_inhibited_class_580() {
        // The line-fill presets are not what an access to chip costs:
        // using the line fill as that would be the plausible wrong number
        // this model was built to avoid.
        for bad in ["a3640,chip=chip", "chip=a3640", "a3640,slow=zorro3"] {
            let err = parse_mem_wait(bad).expect_err(bad);
            assert!(err.contains("cache-inhibited"), "{bad}: {err}");
        }
    }

    #[test]
    fn mem_wait_per_access_presets_go_to_the_cache_inhibited_classes_581() {
        // Measured on the 030 board; an estimate on the 040/060 cards.
        let m = model("a3640,chip=a4000-030-chip", 25.0);
        let at = |kind| {
            let r = m.region(kind).expect("given");
            (r.costs.read_line_clocks, r.costs.write_clocks, r.cached)
        };
        assert_eq!(
            at(RegionKind::Chip),
            (28.35, 14.2, false),
            "1134 and 568 ns"
        );
        let est = model("chip=a3640-chip-est", 25.0);
        let r = est.region(RegionKind::Chip).expect("given");
        assert_eq!(
            (r.costs.read_line_clocks, r.costs.write_clocks),
            (35.55, 21.4),
            "1422 and 856 ns"
        );
        // And they are for those classes only.
        for bad in [
            "a4000-030-chip",
            "a3640-chip-est",
            "a3640,fast=a4000-030-chip",
            "a3640,z3=a3640-chip-est",
            "a3640,slow=a3640-chip-est", // nothing measured for slow RAM
            "a3640,slow=a4000-030-chip",
        ] {
            assert!(parse_mem_wait(bad).is_err(), "--mem-wait {bad}");
        }
        assert!(
            parse_mem_wait("a3640-chip-est")
                .expect_err("not for all memory")
                .contains("give it to a class"),
        );
    }

    #[test]
    fn the_estimate_is_the_030_read_plus_the_bridges_extra_write_time_581() {
        // The one figure here that was not measured, so check how it is
        // made: the 68030 board's longword read (1134 ns), plus what the
        // 040/060 card's bridge adds to a store (856 - 568 ns).
        let preset = |name| {
            MEM_WAIT_PRESETS
                .iter()
                .find(|p| p.name == name)
                .expect(name)
        };
        let (board, card) = (preset("a4000-030-chip"), preset("a3640-chip-est"));
        let ns = |amount| match amount {
            MemWaitAmount::Nanos(ns) => ns,
            MemWaitAmount::Clocks(_) => panic!("chip RAM is bus-bound, so a time"),
        };
        assert_eq!(ns(card.write), 856.0, "the write is a measured store");
        assert_eq!(
            ns(card.read),
            ns(board.read) + (ns(card.write) - ns(board.write))
        );
    }

    #[test]
    fn mem_wait_rejects_bad_class_costs_580() {
        for bad in [
            "a3640,ram=10",         // not a class
            "a3640,chip=",          // no cost
            "a3640,chip=-1",        // negative
            "a3640,chip=nan",       // not finite
            "a3640,chip=10,chip=5", // twice
            "a3640,chip=10,32.6",   // the cost of all memory goes first
            "a3640,chip=10/5/1",    // three figures
            "a3640,chip=10nsns",    // not a number
            "32.6,9.2,1,chip=10",   // too many figures for all memory
        ] {
            assert!(
                parse_mem_wait(bad).is_err(),
                "--mem-wait {bad} should be rejected"
            );
        }
    }

    #[test]
    fn mem_wait_class_costs_reach_the_options_580() {
        let opts = parse_args(
            [
                "--clock-mhz",
                "50",
                "--mem-wait",
                "a3640,chip=1130ns",
                "prog",
            ]
            .iter()
            .map(|s| s.to_string()),
        )
        .expect("parses");
        let model = opts.mem_wait.expect("given");
        assert_eq!(model.base.read_line_clocks, 65.2, "the preset at 50 MHz");
        assert_eq!(
            model
                .region(RegionKind::Chip)
                .map(|r| r.costs.read_line_clocks),
            Some(56.5)
        );
    }

    #[test]
    fn mem_wait_rejects_values_that_would_run_the_cycle_counter_backwards() {
        for bad in ["-1", "32.6,-1", "nan", "inf", "fast", "32.6,9.2,1"] {
            assert!(
                parse_mem_wait(bad).is_err(),
                "--mem-wait {bad} should be rejected"
            );
        }
    }

    #[test]
    fn mem_wait_error_names_the_presets() {
        // A bad value is most likely a misremembered preset name, so
        // the message lists them rather than only describing the
        // numeric form.
        let err = parse_mem_wait("a4000").expect_err("not a preset");
        assert!(err.contains("a3640"), "{err}");
        assert!(err.contains("READ,WRITE"), "{err}");
        assert!(
            err.contains("converted to clocks at --clock-mhz") && err.contains("1304 ns"),
            "{err}"
        );
    }

    fn a3640_model() -> MemWaitModel {
        parse_mem_wait("a3640")
            .expect("preset")
            .in_clocks(Some(25.0))
    }

    #[test]
    fn the_fetch_fill_cost_is_installed_for_the_68040_family_alone() {
        // m68k 0.19's 68020 and 68030 would add a reported stall as bus wait
        // states, which a 16-byte line fill is not: only the 68040 family
        // (the one whose table assumes every fetch hits) gets the cost, and
        // only with both --cache and --mem-wait.
        let installed = |cpu, cache, model: Option<MemWaitModel>| {
            let mut mem = FlatMemory::new(4096);
            enable_fetch_stall_for_cpu(&mut mem, cpu, cache, model);
            mem.fetch_fill_clocks() > 0.0
        };
        for cpu in [CpuType::M68040, CpuType::M68LC040, CpuType::M68EC040] {
            assert!(installed(cpu, true, Some(a3640_model())), "{cpu:?}");
            assert!(
                !installed(cpu, false, Some(a3640_model())),
                "{cpu:?}: no --cache"
            );
            assert!(!installed(cpu, true, None), "{cpu:?}: no --mem-wait");
        }
        for cpu in [
            CpuType::M68000,
            CpuType::M68020,
            CpuType::M68EC020,
            CpuType::M68030,
            CpuType::M68EC030,
            CpuType::M68060,
        ] {
            assert!(!installed(cpu, true, Some(a3640_model())), "{cpu:?}");
        }
    }

    #[test]
    fn mem_wait_without_clock_mhz_is_rejected() {
        // Same posture as --clock-mhz + --jit: an unusable combination
        // fails loudly instead of silently modeling nothing.
        assert!(check_mem_wait_clock_mhz(Some(a3640_model()), None).is_err());
        assert!(check_mem_wait_clock_mhz(Some(a3640_model()), Some(25.0)).is_ok());
        assert!(check_mem_wait_clock_mhz(None, None).is_ok());
    }

    #[test]
    fn mem_wait_rejection_explains_the_fix() {
        let err = check_mem_wait_clock_mhz(Some(a3640_model()), None).expect_err("needs a clock");
        assert!(err.contains("--clock-mhz"), "{err}");
    }

    #[test]
    fn dcache_geometry_for_cpu_is_each_parts_real_organization() {
        // Size decides thrash-vs-fits, associativity decides how much
        // of the answer is conflict-miss noise, and store policy
        // decides whether store-heavy code is billed at all -- see the
        // fn's doc for the Benchwork measurements behind each.
        for cpu in [
            CpuType::M68000,
            CpuType::M68010,
            CpuType::M68020,
            CpuType::M68EC020,
        ] {
            let g = dcache_geometry_for_cpu(cpu);
            assert_eq!(g.bytes, 0, "{cpu:?} has no data cache");
            assert!(!g.copyback, "{cpu:?} cannot copyback what it cannot cache");
        }
        for cpu in [CpuType::M68030, CpuType::M68EC030] {
            let g = dcache_geometry_for_cpu(cpu);
            assert_eq!((g.bytes, g.ways), (256, 1), "{cpu:?}: 256 B, direct-mapped");
            assert!(!g.copyback, "the 68030 has no copyback mode at all");
        }
        for cpu in [CpuType::M68040, CpuType::M68LC040, CpuType::M68EC040] {
            let g = dcache_geometry_for_cpu(cpu);
            assert_eq!(
                (g.bytes, g.ways),
                (4096, 4),
                "{cpu:?}: 4 KiB, 4-way (64 sets)"
            );
            assert!(g.copyback, "AmigaOS runs the 040's data cache copyback");
        }
        let g = dcache_geometry_for_cpu(CpuType::M68060);
        assert_eq!((g.bytes, g.ways), (8192, 4), "8 KiB, 4-way (128 sets)");
        assert!(g.copyback);
    }

    #[test]
    fn mem_wait_flag_parses_onto_options() {
        let opts = parse_args(
            ["--clock-mhz", "25", "--mem-wait", "a3640", "prog"]
                .iter()
                .map(|s| s.to_string()),
        )
        .expect("parses");
        assert_eq!(opts.mem_wait, Some(a3640_model()));
        assert_eq!(
            parse_args(["prog"].iter().map(|s| s.to_string()))
                .expect("parses")
                .mem_wait,
            None,
            "off by default, so existing --clock-mhz numbers stay comparable"
        );
    }

    #[test]
    fn format_mem_timing_reports_the_hit_rate_and_writebacks() {
        use volamos_core::memory::MemTimingCounts;
        let counts = |reads, fills, hits, writes, evictions| MemTimingCounts {
            reads,
            fills,
            hits,
            writes,
            evictions,
            uncached_reads: 0,
            uncached_writes: 0,
        };
        let line = format_mem_timing(counts(4, 1, 3, 2, 1)).expect("some traffic");
        assert!(line.contains("4 data reads"), "{line}");
        assert!(line.contains("4 cache lines"), "{line}");
        assert!(line.contains("75.0% hit"), "{line}");
        // Stores and the bus traffic they actually cause are separate
        // numbers under copyback, where most stores never reach the bus.
        assert!(
            line.contains("2 writes causing 1 dirty-line writebacks"),
            "{line}"
        );
        // Reads and lines are distinct counts: one unaligned read can
        // touch two lines, and the line must not conflate them.
        let unaligned = format_mem_timing(counts(1, 2, 0, 0, 0)).expect("some traffic");
        assert!(
            unaligned.contains("1 data reads touching 2 cache lines"),
            "{unaligned}"
        );
        assert!(
            !line.contains("cache-inhibited"),
            "none, so nothing said: {line}"
        );
        // Chip and slow RAM with a cost of their own touch no line, so the
        // line says how many of the accesses were theirs (issue #580).
        let inhibited = format_mem_timing(MemTimingCounts {
            uncached_reads: 3,
            uncached_writes: 2,
            ..counts(4, 1, 0, 2, 0)
        })
        .expect("some traffic");
        assert!(
            inhibited.contains(
                "3 reads and 2 writes were cache-inhibited bus accesses (chip or slow RAM)"
            ),
            "{inhibited}"
        );
        // No data traffic at all: nothing to say, and no NaN hit rate.
        assert_eq!(format_mem_timing(counts(0, 0, 0, 0, 0)), None);
        // Writes only: no read hit rate to report.
        let writes_only = format_mem_timing(counts(0, 0, 0, 5, 0)).expect("writes happened");
        assert!(!writes_only.contains("hit)"), "{writes_only}");
    }

    #[test]
    fn the_wall_clock_comes_from_date_then_source_date_epoch_then_the_host() {
        use volamos_core::dosdate::WallClock;
        assert_eq!(wall_clock(None, false, None), Ok(WallClock::Host));
        assert_eq!(wall_clock(Some(5), false, None), Ok(WallClock::Frozen(5)));
        assert_eq!(wall_clock(Some(5), true, None), Ok(WallClock::From(5)));
        // --date wins; the variable is only the default.
        let secs = 1_700_000_000;
        assert_eq!(
            wall_clock(None, false, Some("1700000000")),
            Ok(WallClock::Frozen(secs))
        );
        assert_eq!(
            wall_clock(Some(5), false, Some("1700000000")),
            Ok(WallClock::Frozen(5))
        );
        assert_eq!(
            wall_clock(None, true, Some("1700000000")),
            Ok(WallClock::From(secs))
        );
        // Empty is unset, as reproducible-build tools treat it.
        assert_eq!(wall_clock(None, false, Some("")), Ok(WallClock::Host));
        // The variable holds seconds, not an ISO date; --date-advance needs a date.
        assert!(wall_clock(None, false, Some("2023-11-14")).is_err());
        assert!(wall_clock(None, false, Some("soon")).is_err());
        // Ambient 0 or 1 (common) is clamped to the epoch, not refused.
        assert_eq!(
            wall_clock(None, false, Some("0")),
            Ok(WallClock::Frozen(252_460_800))
        );
        assert_eq!(
            wall_clock(None, false, Some("1")),
            Ok(WallClock::Frozen(252_460_800))
        );
        assert!(
            wall_clock(None, true, None)
                .unwrap_err()
                .contains("--date-advance")
        );
    }

    #[test]
    fn value_flag_spellings_cover_every_value_taking_flag() {
        // `split_program_boundary` consumes a value-taking flag's next
        // token; the spellings come from clap's own metadata
        // (`value_flag_spellings`), so this pins the full expected set --
        // if a new value-taking flag appears here unexpectedly, the
        // boundary scan picked it up automatically and this list just
        // needs the new spelling added.
        let mut spellings: Vec<&str> = value_flag_spellings().iter().map(String::as_str).collect();
        spellings.sort_unstable();
        let mut expected = vec![
            "-V",
            "--volume",
            "-D",
            "--disk",
            "-a",
            "--assign",
            "--read-only",
            "--no-sidecars",
            "--path",
            "--timeout",
            "--max-instructions",
            "--date",
            "--var",
            "--term-escapes",
            "--term-charset",
            "--key",
            "--cwd",
            "--auto-assign",
            "--stack",
            "--ram",
            "--chip",
            "--fast",
            "--slow",
            "--accel",
            "--z3",
            "--cpu",
            "--clock-mhz",
            "--mem-wait",
            "--sanitize-ignore-pc",
            "--volumes-dir",
            "--libs-dir",
            "--cpu-library",
            "--report-json",
            "--audio-wav",
            "--audio-stems",
            "--profile",
            "--coverage",
            "--geiger-profile",
            "--geiger-rate",
            "--gdbserver",
            "--config",
            "--completions",
        ];
        expected.sort_unstable();
        assert_eq!(spellings, expected);
    }

    #[test]
    fn net_is_off_by_default() {
        let opts = parse_args(args(&["prog"])).unwrap();
        assert_eq!(opts.net, Net::Off);
        assert_eq!(opts.net.access(), None);
    }

    #[test]
    fn net_flag_reaches_the_host_network() {
        let opts = parse_args(args(&["--net", "prog"])).unwrap();
        assert_eq!(opts.net, Net::Host);
        assert_eq!(opts.program, "prog", "--net took the program as its value");
        let opts = parse_args(args(&["--net=host", "prog"])).unwrap();
        assert_eq!(opts.net, Net::Host);
        // "full" is kept for control of the network interfaces.
        assert!(parse_args(args(&["--net=full", "prog"])).is_err());
    }

    #[test]
    fn net_loopback_reaches_only_the_loopback_interface() {
        use volamos_core::bsdsocket::NetAccess;
        let opts = parse_args(args(&["--net=loopback", "prog", "--net"])).unwrap();
        assert_eq!(opts.net, Net::Loopback);
        assert_eq!(opts.net.access(), Some(NetAccess::Loopback));
        assert_eq!(opts.program, "prog");
        assert_eq!(opts.guest_args, ["--net"]);
        assert!(parse_args(args(&["--net=off", "prog"])).is_err());
    }

    #[test]
    fn equals_form_flag_values_parse() {
        // Regression test for a user report: the old hand-rolled parser
        // only matched exact `--flag` tokens followed by a separate value,
        // so `--clock-mhz=25` fell through to the catch-all and was
        // treated as the program name. clap accepts both spellings.
        let opts = parse_args(args(&["--clock-mhz=25", "--stack=256K", "prog"])).unwrap();
        assert_eq!(opts.clock_mhz, Some(25.0));
        assert_eq!(opts.stack_size, 256 * 1024);
        assert_eq!(opts.program, "prog");
    }

    #[test]
    fn format_native_calls_names_top_handlers_and_the_copy_total() {
        let counts = vec![
            ("exec.library/CopyMem".to_string(), 1200),
            ("dos.library/Write".to_string(), 30),
            ("dos.library/Open".to_string(), 1),
        ];
        let line = format_native_calls(&counts, 480_000).unwrap();
        assert_eq!(
            line,
            "1231 native library calls ran in zero emulated cycles: \
             exec.library/CopyMem x1200, dos.library/Write x30, dos.library/Open x1; \
             CopyMem/CopyMemQuick moved 480000 bytes natively"
        );
    }

    #[test]
    fn format_native_calls_folds_the_tail_and_omits_a_zero_copy_clause() {
        let counts: Vec<(String, u64)> = (0..8)
            .map(|i| (format!("lib/handler{i}"), 10 - i))
            .collect();
        let line = format_native_calls(&counts, 0).unwrap();
        assert!(
            line.ends_with(", and 3 more"),
            "8 handlers, top 5 named: {line}"
        );
        assert!(
            !line.contains("CopyMem"),
            "no copy clause when nothing was copied: {line}"
        );
    }

    #[test]
    fn format_native_calls_reports_nothing_for_a_run_with_no_library_calls() {
        assert_eq!(format_native_calls(&[], 0), None);
    }

    #[test]
    fn repeated_volume_and_assign_flags_preserve_relative_order() {
        // -V and -a accumulate independently but each must keep its own
        // flags' command-line order -- `default_cwd`'s "first -V, else
        // first -a" rule depends on this.
        let opts = parse_args(args(&[
            "-V",
            "FIRST:/host/first",
            "-a",
            "A1:target1",
            "-V",
            "SECOND:/host/second",
            "-a",
            "A2:target2",
            "prog",
        ]))
        .unwrap();
        assert_eq!(
            opts.volumes,
            vec![
                ("FIRST".to_string(), PathBuf::from("/host/first")),
                ("SECOND".to_string(), PathBuf::from("/host/second")),
            ]
        );
        assert_eq!(
            opts.assigns,
            vec![
                ("A1".to_string(), vec!["target1".to_string()]),
                ("A2".to_string(), vec!["target2".to_string()]),
            ]
        );
    }

    #[test]
    fn default_jit_is_off() {
        let opts = parse_args(args(&["prog"])).unwrap();
        assert!(!opts.jit);
    }

    #[test]
    fn jit_flag_enables_jit() {
        let opts = parse_args(args(&["--jit", "prog"])).unwrap();
        assert!(opts.jit);
    }

    /// Test: the exit-time cycle report's wording and arithmetic.
    /// Pins the seconds conversion (cycles / clock_hz) and the MHz the
    /// line quotes back, so a future change to either is a deliberate
    /// one -- a benchmark harness may well be parsing this line.
    #[test]
    fn emulated_cycles_line_reports_cycles_and_derived_seconds() {
        // 25_000_000 cycles at 25 MHz is exactly one second, which makes
        // the conversion checkable by inspection rather than by
        // replicating the arithmetic the code under test performs.
        assert_eq!(
            format_emulated_cycles(25_000_000, 25_000_000.0).unwrap(),
            "25000000 emulated cycles, 1.000000 s at 25 MHz"
        );
        // A fractional rate, as Copperline's own benchmark config uses.
        assert_eq!(
            format_emulated_cycles(7_093_790, 7_093_790.0).unwrap(),
            "7093790 emulated cycles, 1.000000 s at 7.09379 MHz"
        );
        // A run that executed nothing still reports, rather than
        // silently omitting the line: "zero cycles" is a result.
        assert_eq!(
            format_emulated_cycles(0, 25_000_000.0).unwrap(),
            "0 emulated cycles, 0.000000 s at 25 MHz"
        );
    }

    /// Test: the work line's counts and both derived ratios.
    ///
    /// Pins the wording and the arithmetic, since a benchmark harness may
    /// parse this, and pins that reads and writes are reported separately
    /// rather than only as a total -- the write count is the one carrying
    /// no instruction-fetch component, so collapsing them would destroy
    /// the line's most useful signal (see `format_emulated_work`'s doc).
    #[test]
    fn emulated_work_line_reports_counts_and_both_ratios() {
        let line = format_emulated_work(1_000, 100, 180, 20).unwrap();
        assert_eq!(
            line,
            "100 instructions, 200 bus accesses (180 read / 20 write), 10.00 cycles/instr, 2.00 accesses/instr"
        );
    }

    /// Test: no work line at all when nothing retired, rather than a line
    /// full of divide-by-zero `NaN`/`inf` ratios.
    #[test]
    fn emulated_work_line_is_omitted_when_no_instruction_retired() {
        assert!(format_emulated_work(0, 0, 0, 0).is_none());
        // Cycles and accesses without a retired instruction still has no
        // meaningful denominator.
        assert!(format_emulated_work(500, 0, 12, 3).is_none());
    }

    /// Test: a non-positive clock rate formats to nothing rather than to
    /// an `inf`/`NaN` seconds figure. Unreachable through the CLI --
    /// `parse_clock_mhz` rejects these well before here -- but the
    /// formatter is responsible for what it emits regardless of who
    /// calls it, and a bogus number in a benchmark log is worse than a
    /// missing line.
    #[test]
    fn emulated_cycles_line_is_omitted_for_a_nonpositive_clock_rate() {
        assert!(format_emulated_cycles(1_000, 0.0).is_none());
        assert!(format_emulated_cycles(1_000, -25_000_000.0).is_none());
        assert!(format_emulated_cycles(1_000, f64::NAN).is_none());
    }

    #[test]
    fn no_jit_flag_after_jit_wins() {
        let opts = parse_args(args(&["--jit", "--no-jit", "prog"])).unwrap();
        assert!(!opts.jit);
    }

    #[test]
    fn default_sanitize_is_off() {
        let opts = parse_args(args(&["prog"])).unwrap();
        assert!(!opts.sanitize.enabled);
        assert!(!opts.sanitize.uninit);
        assert!(opts.sanitize.ignore_pcs.is_empty());
    }

    #[test]
    fn sanitize_flag_enables_sanitize() {
        let opts = parse_args(args(&["--sanitize", "prog"])).unwrap();
        assert!(opts.sanitize.enabled);
        assert!(
            !opts.sanitize.uninit,
            "--sanitize alone must not turn on uninitialized-read reporting"
        );
    }

    #[test]
    fn dirty_heap_is_independent_of_sanitize() {
        // --dirty-heap must NOT imply --sanitize: it changes what the
        // guest sees and is useful with no shadow map at all.
        let opts = parse_args(args(&["--dirty-heap", "prog"])).unwrap();
        assert!(opts.sanitize.dirty_heap);
        assert!(
            !opts.sanitize.enabled,
            "--dirty-heap must not turn the sanitizer on"
        );

        // ...and --sanitize must not imply --dirty-heap, or the
        // detector would start perturbing the program it watches.
        let opts = parse_args(args(&["--sanitize", "prog"])).unwrap();
        assert!(opts.sanitize.enabled);
        assert!(!opts.sanitize.dirty_heap);
    }

    #[test]
    fn sanitize_uninit_implies_sanitize() {
        // Asking for uninitialized-read reporting without the shadow
        // map installed could only be a mistake, so the flag implies
        // --sanitize rather than silently doing nothing.
        let opts = parse_args(args(&["--sanitize-uninit", "prog"])).unwrap();
        assert!(opts.sanitize.enabled);
        assert!(opts.sanitize.uninit);
    }

    #[test]
    fn sanitize_lowmem_and_wild_imply_sanitize_and_are_independent() {
        let opts = parse_args(args(&["--sanitize", "prog"])).unwrap();
        assert!(!opts.sanitize.lowmem && !opts.sanitize.wild);

        let opts = parse_args(args(&["--sanitize-lowmem", "prog"])).unwrap();
        assert!(opts.sanitize.enabled && opts.sanitize.lowmem && !opts.sanitize.wild);

        let opts = parse_args(args(&["--sanitize-wild", "prog"])).unwrap();
        assert!(opts.sanitize.enabled && opts.sanitize.wild && !opts.sanitize.lowmem);
    }

    #[test]
    fn sanitize_ignore_pc_accepts_hex_and_decimal_and_repeats() {
        let opts = parse_args(args(&[
            "--sanitize",
            "--sanitize-ignore-pc",
            "0xe14a",
            "--sanitize-ignore-pc",
            "4096",
            "prog",
        ]))
        .unwrap();
        assert_eq!(opts.sanitize.ignore_pcs, vec![0xe14a, 4096]);
    }

    #[test]
    fn sanitize_ignore_pc_rejects_a_bad_address_and_a_missing_one() {
        assert!(parse_args(args(&["--sanitize-ignore-pc", "nonsense", "prog"])).is_err());
        assert!(parse_args(args(&["--sanitize-ignore-pc"])).is_err());
    }

    #[test]
    fn sanitize_flag_does_not_disable_the_jit_flag_itself() {
        // --sanitize forces the *effective* JIT off at the CPU (see
        // `run`/`run_nested_program`), but `Options::jit` itself just
        // records what --jit/--no-jit said -- the two are independent
        // settings, combined only where the CPU is actually configured.
        let opts = parse_args(args(&["--jit", "--sanitize", "prog"])).unwrap();
        assert!(opts.jit);
        assert!(opts.sanitize.enabled);
    }

    // --- --clock-mhz (issue #102) ---

    #[test]
    fn default_clock_mhz_is_off() {
        let opts = parse_args(args(&["prog"])).unwrap();
        assert_eq!(opts.clock_mhz, None);
    }

    #[test]
    fn clock_mhz_flag_accepts_an_integer_value() {
        let opts = parse_args(args(&["--clock-mhz", "25", "prog"])).unwrap();
        assert_eq!(opts.clock_mhz, Some(25.0));
    }

    #[test]
    fn clock_mhz_flag_accepts_a_fractional_value() {
        // Copperline's own A600/Gayle configuration models a 25 MHz
        // 68000, and a real accelerator's rated speed is routinely a
        // fraction (e.g. an NTSC-derived clock-doubler board) -- an
        // integer-only parser would force rounding away the exact rate
        // a caller is trying to model, so fractional MHz must parse.
        let opts = parse_args(args(&["--clock-mhz", "7.14", "prog"])).unwrap();
        assert_eq!(opts.clock_mhz, Some(7.14));
    }

    #[test]
    fn clock_mhz_flag_rejects_zero_negative_and_non_numeric() {
        assert!(parse_args(args(&["--clock-mhz", "0", "prog"])).is_err());
        assert!(parse_args(args(&["--clock-mhz", "-5", "prog"])).is_err());
        assert!(parse_args(args(&["--clock-mhz", "nonsense", "prog"])).is_err());
        assert!(parse_args(args(&["--clock-mhz"])).is_err());
    }

    #[test]
    fn clock_mhz_flag_rejects_nan_and_infinity() {
        // f64::parse happily accepts these spellings; --clock-mhz must
        // not, or they'd poison every downstream division in
        // M68kCpu::run_via_cycles/read_eclock_handler.
        assert!(parse_args(args(&["--clock-mhz", "NaN", "prog"])).is_err());
        assert!(parse_args(args(&["--clock-mhz", "inf", "prog"])).is_err());
        assert!(parse_args(args(&["--clock-mhz", "-inf", "prog"])).is_err());
    }

    #[test]
    fn clock_mhz_flag_rejects_an_absurdly_high_value() {
        assert!(parse_args(args(&["--clock-mhz", "1000000", "prog"])).is_err());
    }

    #[test]
    fn clock_mhz_flag_rejects_an_absurdly_low_value() {
        // Without a floor, --clock-mhz 1e-30 parses as an ordinary
        // positive finite f64 and drives every ReadEClock tick count to
        // f64::INFINITY, silently saturating to u64::MAX on the cast --
        // no panic, but a benchmark reporting the largest possible tick
        // count instead of a clear rejection is exactly the "looks
        // fine, isn't" result this flag exists to avoid.
        assert!(parse_args(args(&["--clock-mhz", "1e-30", "prog"])).is_err());
    }

    #[test]
    fn clock_mhz_with_explicit_jit_is_rejected_by_check_clock_mhz_jit() {
        // run_batch (the JIT path) never surfaces a cycle count at all,
        // so there is nothing for --clock-mhz to derive ReadEClock's
        // emulated time from -- this must be a clean error, not a
        // silent fallback to the host clock or to --no-jit behavior.
        let opts = parse_args(args(&["--clock-mhz", "25", "--jit", "prog"])).unwrap();
        assert_eq!(opts.jit_source, JitSource::CommandLine);
        assert!(check_clock_mhz_jit(opts.clock_mhz, opts.jit, opts.jit_source).is_err());
    }

    #[test]
    fn clock_mhz_with_default_jit_is_accepted_by_check_clock_mhz_jit() {
        // --jit defaults to off (see default_jit_is_off), so an
        // ordinary --clock-mhz run with no --jit/--no-jit mentioned at
        // all must not spuriously trip the mutual-exclusion check --
        // only an explicit jit=true (which can only come from an
        // explicit --jit or a config file's JIT=true) may.
        let opts = parse_args(args(&["--clock-mhz", "25", "prog"])).unwrap();
        assert!(!opts.jit);
        assert_eq!(opts.jit_source, JitSource::Default);
        assert!(check_clock_mhz_jit(opts.clock_mhz, opts.jit, opts.jit_source).is_ok());
    }

    #[test]
    fn clock_mhz_with_explicit_no_jit_is_accepted_by_check_clock_mhz_jit() {
        let opts = parse_args(args(&["--clock-mhz", "25", "--no-jit", "prog"])).unwrap();
        assert!(check_clock_mhz_jit(opts.clock_mhz, opts.jit, opts.jit_source).is_ok());
    }

    #[test]
    fn clock_mhz_jit_error_names_no_jit_when_jit_came_from_the_command_line() {
        let err = check_clock_mhz_jit(Some(25.0), true, JitSource::CommandLine).unwrap_err();
        assert!(
            err.contains("drop --jit"),
            "error should point at the --jit the user actually typed: {err}"
        );
    }

    #[test]
    fn clock_mhz_jit_error_names_the_config_file_when_jit_came_from_one() {
        // A JIT=true sitting in ~/.volamos/.volamos, with no --jit typed
        // on this command line, must not be blamed on a --jit the user
        // never wrote -- the message should point at --no-jit/the
        // config file instead.
        let err = check_clock_mhz_jit(Some(25.0), true, JitSource::ConfigFile).unwrap_err();
        assert!(
            !err.contains("drop --jit"),
            "error should not blame a --jit the user never typed: {err}"
        );
        assert!(
            err.contains("--no-jit") && err.contains("config"),
            "error should mention overriding via --no-jit or editing the config file: {err}"
        );
    }

    #[test]
    fn audio_is_refused_without_the_host_audio_feature_and_with_clock_mhz() {
        let mut opts = parse_args(args(&["prog"])).unwrap();
        assert!(check_audio(&opts).is_ok(), "no --audio, nothing to refuse");
        opts.audio_live = true;
        let err = check_audio(&opts);
        if cfg!(feature = "host-audio") {
            assert!(err.is_ok(), "{err:?}");
            opts.clock_mhz = Some(25.0);
            let err = check_audio(&opts).unwrap_err();
            assert!(
                err.contains("--clock-mhz") && err.contains("--audio-wav"),
                "{err}"
            );
        } else {
            let err = err.unwrap_err();
            assert!(
                err.contains("host-audio") && err.contains("--audio-wav"),
                "{err}"
            );
        }
    }

    #[test]
    fn audio_wav_alone_is_never_refused() {
        let mut opts = parse_args(args(&["--clock-mhz", "25", "prog"])).unwrap();
        opts.audio_wav = Some(PathBuf::from("out.wav"));
        assert!(check_audio(&opts).is_ok());
    }

    #[test]
    fn clock_mhz_with_sanitize_is_rejected() {
        // run_via_cycles (the --clock-mhz execution path) skips every
        // per-instruction sanitizer hook -- see check_clock_mhz_sanitize's
        // doc. Running both together must be a clean error, not a
        // silently-incomplete "no violations" report.
        let opts = parse_args(args(&["--clock-mhz", "25", "--sanitize", "prog"])).unwrap();
        assert!(check_clock_mhz_sanitize(opts.clock_mhz, opts.sanitize.enabled).is_err());
    }

    #[test]
    fn clock_mhz_without_sanitize_is_accepted_by_check_clock_mhz_sanitize() {
        let opts = parse_args(args(&["--clock-mhz", "25", "prog"])).unwrap();
        assert!(check_clock_mhz_sanitize(opts.clock_mhz, opts.sanitize.enabled).is_ok());
    }

    #[test]
    fn sanitize_without_clock_mhz_is_accepted_by_check_clock_mhz_sanitize() {
        let opts = parse_args(args(&["--sanitize", "prog"])).unwrap();
        assert!(check_clock_mhz_sanitize(opts.clock_mhz, opts.sanitize.enabled).is_ok());
    }

    // --- --cache (issue #148) ---

    #[test]
    fn default_cache_is_off() {
        // Pre-issue-#148 behavior (every fetch a free hit) is the
        // default -- opt in, so existing --clock-mhz numbers stay
        // comparable, matching issue #148's own ask.
        let opts = parse_args(args(&["prog"])).unwrap();
        assert!(!opts.cache);
    }

    #[test]
    fn cache_flag_turns_it_on() {
        let opts = parse_args(args(&["--cache", "prog"])).unwrap();
        assert!(opts.cache);
    }

    #[test]
    fn cache_is_cli_only_not_a_config_override() {
        // Like --sanitize/--net/--clock-mhz/--fpsp, this must
        // never be settable via ~/.volamos/.volamos -- see
        // `Options::cache`'s doc. `cli_to_raw`'s `config::Overrides`
        // literal has no field for it at all, so this documents the
        // invariant: the flag's value flows out of `cli_to_raw` as a
        // plain `bool` alongside (not inside) `overrides`.
        let (overrides, _, _, cache, _, _, _, _, _, _) =
            parse_args_raw(args(&["--cache", "prog"])).unwrap();
        assert!(cache);
        let _ = overrides;
    }

    #[test]
    fn icache_size_for_cpu_matches_the_flags_documented_sizing() {
        for cpu in [
            CpuType::M68EC020,
            CpuType::M68020,
            CpuType::M68EC030,
            CpuType::M68030,
        ] {
            assert_eq!(icache_size_for_cpu(cpu), Some(256), "{cpu:?}");
        }
        for cpu in [
            CpuType::M68EC040,
            CpuType::M68LC040,
            CpuType::M68040,
            CpuType::M68060,
        ] {
            assert_eq!(icache_size_for_cpu(cpu), Some(4096), "{cpu:?}");
        }
        for cpu in [CpuType::M68000, CpuType::M68010, CpuType::SCC68070] {
            assert_eq!(
                icache_size_for_cpu(cpu),
                None,
                "{cpu:?} has no on-chip instruction cache on real hardware"
            );
        }
    }

    // --- --fpsp (issue #129) ---

    #[test]
    fn default_fpsp_is_off() {
        // Real-hardware-faithful trapping is the default -- see
        // `volamos_core::backend::M68kCpu::set_emulate_unimplemented_060`'s
        // doc for why this must never silently flip on.
        let opts = parse_args(args(&["prog"])).unwrap();
        assert_eq!(opts.fpsp, Fpsp::Off);
    }

    #[test]
    fn fpsp_flag_turns_it_all_on() {
        let opts = parse_args(args(&["--fpsp", "prog"])).unwrap();
        assert_eq!(opts.fpsp, Fpsp::Full);
        assert_eq!(opts.program, "prog", "--fpsp took the program as its value");
        // The program's own arguments, flags included, stay its own.
        let opts = parse_args(args(&["--fpsp", "prog", "--stack", "x"])).unwrap();
        assert_eq!(opts.program, "prog");
        assert_eq!(opts.guest_args, ["--stack", "x"]);
    }

    #[test]
    fn fpsp_takes_full_or_data_after_an_equals_sign() {
        let opts = parse_args(args(&["--fpsp=full", "prog"])).unwrap();
        assert_eq!(opts.fpsp, Fpsp::Full);
        let opts = parse_args(args(&["--fpsp=data", "prog"])).unwrap();
        assert_eq!(opts.fpsp, Fpsp::Data);
        assert_eq!(opts.program, "prog");
        assert!(parse_args(args(&["--fpsp=off", "prog"])).is_err());
    }

    #[test]
    fn fpsp_emulate_old_spelling_still_works() {
        let opts = parse_args(args(&["--fpsp-emulate", "prog"])).unwrap();
        assert_eq!(opts.fpsp, Fpsp::Full);
        assert_eq!(opts.program, "prog");
    }

    #[test]
    fn fpsp_data_wins_over_the_old_spelling() {
        let opts = parse_args(args(&["--fpsp=data", "--fpsp-emulate", "prog"])).unwrap();
        assert_eq!(opts.fpsp, Fpsp::Data);
        let opts = parse_args(args(&["--fpsp-emulate", "--fpsp=data", "prog"])).unwrap();
        assert_eq!(opts.fpsp, Fpsp::Data);
    }

    #[test]
    fn fpsp_emulate_old_spelling_conflicts_with_cpu_library_by_its_own_name() {
        let err = parse_args(args(&[
            "--fpsp-emulate",
            "--cpu-library",
            "x.library",
            "prog",
        ]))
        .unwrap_err();
        assert!(err.contains("--fpsp-emulate"), "{err}");
    }

    #[test]
    fn fpsp_emulate_old_spelling_is_hidden_from_help() {
        use clap::CommandFactory;
        let help = Cli::command().render_long_help().to_string();
        assert!(help.contains("--fpsp"), "{help}");
        assert!(!help.contains("fpsp-emulate"), "{help}");
    }

    #[test]
    fn fpsp_is_cli_only_not_a_config_override() {
        // Like --sanitize/--net/--clock-mhz, this must never be settable
        // via ~/.volamos/.volamos -- see `Options::fpsp`'s doc.
        // `cli_to_raw`'s `config::Overrides` literal has no field for
        // it at all, so this is really just documenting the invariant:
        // the flag's value flows out of `cli_to_raw` as a plain `Fpsp`
        // alongside (not inside) `overrides`.
        let (overrides, _, _, _, _, fpsp, _, _, _, _) =
            parse_args_raw(args(&["--fpsp", "prog"])).unwrap();
        assert_eq!(fpsp, Fpsp::Full);
        // `Overrides` has no `fpsp` field to assert on by name;
        // the absence of one is exactly the point -- a stray
        // `FPSP_EMULATE=` key in a config file has no field to land in.
        let _ = overrides;
    }

    #[test]
    fn stack_report_flag_turns_it_on() {
        let opts = parse_args(args(&["--stack-report", "prog"])).unwrap();
        assert!(opts.stack_report);
    }

    #[test]
    fn stack_report_is_off_by_default() {
        let opts = parse_args(args(&["prog"])).unwrap();
        assert!(!opts.stack_report);
    }

    #[test]
    fn stack_report_is_cli_only_not_a_config_override() {
        // Like --sanitize/--net/--clock-mhz/--fpsp, this must
        // never be settable via ~/.volamos/.volamos -- see
        // `Options::stack_report`'s doc. `cli_to_raw`'s
        // `config::Overrides` literal has no field for it at all, so
        // this is really just documenting the invariant: the flag's
        // value flows out of `cli_to_raw` as a plain `bool` alongside
        // (not inside) `overrides`.
        let (overrides, _, _, _, _, _, stack_report, _, _, _) =
            parse_args_raw(args(&["--stack-report", "prog"])).unwrap();
        assert!(stack_report);
        let _ = overrides;
    }

    // --- --uae-debug (issue #140) ---

    #[test]
    fn default_uae_debug_is_off() {
        let opts = parse_args(args(&["prog"])).unwrap();
        assert!(!opts.sanitize.uae_debug);
        assert!(!opts.sanitize.forces_interpreter());
    }

    #[test]
    fn uae_debug_flag_turns_it_on_without_touching_sanitize() {
        let opts = parse_args(args(&["--uae-debug", "prog"])).unwrap();
        assert!(opts.sanitize.uae_debug);
        assert!(!opts.sanitize.enabled, "it observes nothing");
        assert!(!opts.sanitize.dirty_heap);
        assert!(opts.sanitize.forces_interpreter());
    }

    #[test]
    fn uae_debug_is_not_parsed_after_the_program() {
        // Everything after <program> belongs to the guest.
        let opts = parse_args(args(&["prog", "--uae-debug"])).unwrap();
        assert!(!opts.sanitize.uae_debug);
        assert_eq!(opts.guest_args, vec!["--uae-debug".to_string()]);
    }

    #[test]
    fn uae_debug_does_not_change_the_jit_setting_it_overrides() {
        // Like --sanitize: Options::jit records what --jit said; the two
        // are combined where the CPU is configured (`forces_interpreter`).
        let opts = parse_args(args(&["--jit", "--uae-debug", "prog"])).unwrap();
        assert!(opts.jit);
        assert!(opts.sanitize.forces_interpreter());
    }

    #[test]
    fn uae_debug_is_cli_only_not_a_config_override() {
        // The flag flows out of `cli_to_raw` inside `InstrumentationOptions`,
        // alongside (never inside) `config::Overrides`; and the config
        // parser has no such key (see config.rs's matching test).
        let (_, instrumentation, ..) = parse_args_raw(args(&["--uae-debug", "prog"])).unwrap();
        assert!(instrumentation.uae_debug);
    }

    // --- --emu68-debug (issue #140) ---

    #[test]
    fn default_emu68_debug_is_off() {
        let opts = parse_args(args(&["prog"])).unwrap();
        assert!(!opts.sanitize.emu68_debug);
        assert!(!opts.sanitize.forces_interpreter());
    }

    #[test]
    fn emu68_debug_flag_is_independent_of_uae_debug_and_sanitize() {
        let opts = parse_args(args(&["--emu68-debug", "prog"])).unwrap();
        assert!(opts.sanitize.emu68_debug);
        assert!(!opts.sanitize.uae_debug);
        assert!(!opts.sanitize.enabled);
        assert!(opts.sanitize.forces_interpreter());
        let both = parse_args(args(&["--uae-debug", "--emu68-debug", "prog"])).unwrap();
        assert!(both.sanitize.uae_debug && both.sanitize.emu68_debug);
    }

    #[test]
    fn emu68_debug_is_not_parsed_after_the_program() {
        let opts = parse_args(args(&["prog", "--emu68-debug"])).unwrap();
        assert!(!opts.sanitize.emu68_debug);
        assert_eq!(opts.guest_args, vec!["--emu68-debug".to_string()]);
    }

    #[test]
    fn emu68_debug_overrides_jit() {
        let opts = parse_args(args(&["--jit", "--emu68-debug", "prog"])).unwrap();
        assert!(opts.jit);
        assert!(opts.sanitize.forces_interpreter());
    }

    #[test]
    fn emu68_debug_is_cli_only_not_a_config_override() {
        let (_, instrumentation, ..) = parse_args_raw(args(&["--emu68-debug", "prog"])).unwrap();
        assert!(instrumentation.emu68_debug);
    }

    // --- --defaults/--no-defaults/--volumes-dir (issue #43) ---
    //
    // `standard_volumes`/`volumes_dir` are consumed by `main` before
    // `resolve` ever runs (deciding whether/where to merge in
    // `config::built_in_defaults`), so they don't surface on `Options`
    // itself -- these check `parse_args_raw`'s `Overrides` directly,
    // unlike every test above.

    #[test]
    fn defaults_flag_sets_standard_volumes_on() {
        let (overrides, _, _, _, _, _, _, _, _, _) =
            parse_args_raw(args(&["--defaults", "prog"])).unwrap();
        assert_eq!(overrides.standard_volumes, Some(true));
    }

    #[test]
    fn no_defaults_flag_sets_standard_volumes_off() {
        let (overrides, _, _, _, _, _, _, _, _, _) =
            parse_args_raw(args(&["--no-defaults", "prog"])).unwrap();
        assert_eq!(overrides.standard_volumes, Some(false));
    }

    #[test]
    fn default_standard_volumes_is_unset() {
        // Resolved to "on" by `main` (`.unwrap_or(true)`), but the raw
        // CLI parse itself must report "not specified", so a config
        // file's own DEFAULTS= can still be told apart from an explicit
        // --defaults.
        let (overrides, _, _, _, _, _, _, _, _, _) = parse_args_raw(args(&["prog"])).unwrap();
        assert_eq!(overrides.standard_volumes, None);
    }

    #[test]
    fn volumes_dir_flag_sets_the_override() {
        let (overrides, _, _, _, _, _, _, _, _, _) =
            parse_args_raw(args(&["--volumes-dir", "/custom/vols", "prog"])).unwrap();
        assert_eq!(overrides.volumes_dir, Some(PathBuf::from("/custom/vols")));
    }

    #[test]
    fn volumes_dir_missing_value_is_an_error() {
        let err = parse_args_raw(args(&["--volumes-dir"])).unwrap_err();
        assert!(
            err.contains("--volumes-dir") && err.contains("value is required"),
            "unexpected message: {err}"
        );
    }

    // --- attn_flags_for ---
    //
    // Independently-computed expected values (not just re-deriving the
    // same OR chain the implementation uses), matching the real,
    // verified exec/execbase.h bit positions: AFF_68010=1<<0,
    // AFF_68020=1<<1, AFF_68030=1<<2, AFF_68040=1<<3, AFF_68881=1<<4,
    // AFF_68882=1<<5, AFF_FPU40=1<<6, AFF_68060=1<<7.

    #[test]
    fn attn_flags_68000_is_zero() {
        assert_eq!(attn_flags_for(CpuType::M68000, false, false), 0);
        // --fpu on a 68000 is a no-op -- no coprocessor interface at
        // all below 68020 (see M68kCpu::with_config's doc).
        assert_eq!(attn_flags_for(CpuType::M68000, true, false), 0);
    }

    #[test]
    fn attn_flags_68010_sets_only_its_own_bit() {
        assert_eq!(attn_flags_for(CpuType::M68010, false, false), 0x1);
    }

    #[test]
    fn attn_flags_68020_sets_68010_and_68020_bits() {
        assert_eq!(attn_flags_for(CpuType::M68020, false, false), 0x1 | 0x2);
        assert_eq!(attn_flags_for(CpuType::M68EC020, false, false), 0x1 | 0x2);
    }

    #[test]
    fn attn_flags_68030_sets_68010_68020_68030_bits() {
        assert_eq!(
            attn_flags_for(CpuType::M68030, false, false),
            0x1 | 0x2 | 0x4
        );
    }

    #[test]
    fn attn_flags_68040_with_fpu_sets_fpu40_and_the_68881_68882_pair() {
        // Issues #167/#174/#175: `fpu` is the *resolved* value by the
        // time attn_flags_for sees it (resolve_cpu_and_fpu defaults it
        // to true for the full 68040/68060, and an explicit
        // `--cpu 68040 --no-fpu` is substituted to M68EC040 before ever
        // reaching this function with fpu=false). With the FPU present,
        // AFF_68881|AFF_68882 are set *as well as* AFF_FPU40, matching
        // a real 68040/68060 system booted with SetPatch
        // (68040.library/68060.library loaded) -- programs commonly
        // test AFF_68881 alone to mean "an FPU is present"
        // (ixemul.library's init is one, issue #175).
        assert_eq!(
            attn_flags_for(CpuType::M68040, true, false),
            0x1 | 0x2 | 0x4 | 0x8 | (1 << 4) | (1 << 5) | (1 << 6)
        );
    }

    #[test]
    fn attn_flags_68060_with_fpu_sets_fpu40_and_the_68881_68882_pair() {
        // Same as the 68040 test above, plus the 68060's own bit.
        assert_eq!(
            attn_flags_for(CpuType::M68060, true, false),
            0x1 | 0x2 | 0x4 | 0x8 | (1 << 4) | (1 << 5) | (1 << 6) | 0x80
        );
    }

    #[test]
    fn attn_flags_68060_without_fpu_advertises_no_fpu_bits() {
        // The FPU-less 68LC060/68EC060 case (`--cpu 68060 --no-fpu`,
        // the only way fpu=false reaches here for a full 68060 after
        // resolve_cpu_and_fpu): no FPU of any kind to advertise, so
        // none of AFF_FPU40/AFF_68881/AFF_68882 may be set -- a guest
        // probing AttnFlags must see the same "no FPU" a real LC/EC060
        // machine reports.
        assert_eq!(
            attn_flags_for(CpuType::M68060, false, false),
            0x1 | 0x2 | 0x4 | 0x8 | 0x80
        );
    }

    #[test]
    fn cpu_library_leaves_the_68881_68882_pair_to_the_library() {
        // Before SetPatch a 68040 or 68060 FPU is AFF_FPU40 alone: the
        // CPU library sets the pair once its handlers are in.
        assert_eq!(
            attn_flags_for(CpuType::M68060, true, true),
            0x1 | 0x2 | 0x4 | 0x8 | (1 << 6) | 0x80
        );
        assert_eq!(
            attn_flags_for(CpuType::M68040, true, true),
            0x1 | 0x2 | 0x4 | 0x8 | (1 << 6)
        );
        // A 68881/68882 coprocessor needs no library: its bits stay.
        assert_eq!(
            attn_flags_for(CpuType::M68030, true, true),
            attn_flags_for(CpuType::M68030, true, false)
        );
    }

    #[test]
    fn attn_flags_68020_with_fpu_sets_68881_and_68882() {
        assert_eq!(
            attn_flags_for(CpuType::M68020, true, false),
            0x1 | 0x2 | (1 << 4) | (1 << 5)
        );
    }

    #[test]
    fn attn_flags_68030_with_fpu_sets_68881_and_68882() {
        assert_eq!(
            attn_flags_for(CpuType::M68030, true, false),
            0x1 | 0x2 | 0x4 | (1 << 4) | (1 << 5)
        );
    }

    #[test]
    fn attn_flags_68ec040_with_fpu_has_no_fpu_bit() {
        // M68EC040 has no on-die FPU and no external-68881-socket
        // option -- --fpu is a documented no-op there.
        assert_eq!(
            attn_flags_for(CpuType::M68EC040, true, false),
            attn_flags_for(CpuType::M68EC040, false, false)
        );
    }

    #[test]
    fn attn_flags_scc68070_is_zero() {
        // No documented AFF_* bit exists for this model.
        assert_eq!(attn_flags_for(CpuType::SCC68070, false, false), 0);
        assert_eq!(attn_flags_for(CpuType::SCC68070, true, false), 0);
    }

    /// Appends a big-endian `u32` to `buf`.
    fn push_u32(buf: &mut Vec<u8>, v: u32) {
        buf.extend_from_slice(&v.to_be_bytes());
    }

    /// Builds a minimal single-hunk `HUNK_HEADER` + `HUNK_CODE` +
    /// `HUNK_END` executable file whose code is exactly `code`
    /// (must be a multiple of 4 bytes) -- enough for
    /// [`volamos_core::loader::parse`]/`load` to accept, with no
    /// relocations. Mirrors `volamos_core::loader`'s own
    /// `build_single_hunk_code_file` test helper (not reusable here --
    /// private to that crate's `#[cfg(test)]` module), kept minimal
    /// since this is only ever used to drive [`build_nested_runtime`]'s
    /// own tests below with a single hand-picked opcode.
    fn build_single_hunk_code_file(code: &[u8]) -> Vec<u8> {
        assert_eq!(
            code.len() % 4,
            0,
            "test helper requires longword-aligned code"
        );
        const HUNK_HEADER: u32 = 0x3F3;
        const HUNK_CODE: u32 = 0x3E9;
        const HUNK_END: u32 = 0x3F2;
        let mut buf = Vec::new();
        push_u32(&mut buf, HUNK_HEADER);
        push_u32(&mut buf, 0); // no resident library names
        push_u32(&mut buf, 1); // table_size: 1 hunk
        push_u32(&mut buf, 0); // first_hunk
        push_u32(&mut buf, 0); // last_hunk
        push_u32(&mut buf, (code.len() / 4) as u32); // hunk 0 size (longwords)
        push_u32(&mut buf, HUNK_CODE);
        push_u32(&mut buf, (code.len() / 4) as u32);
        buf.extend_from_slice(code);
        push_u32(&mut buf, HUNK_END);
        buf
    }

    struct NestedTempFile {
        path: PathBuf,
    }

    impl NestedTempFile {
        /// Writes `code` as a minimal hunk executable to a fresh,
        /// uniquely-named temp file -- see [`build_single_hunk_code_file`].
        fn new(tag: &str, code: &[u8]) -> Self {
            static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let pid = std::process::id();
            let path =
                std::env::temp_dir().join(format!("volamos-nested-runtime-test-{tag}-{pid}-{n}"));
            std::fs::write(&path, build_single_hunk_code_file(code)).expect("write temp hunk file");
            NestedTempFile { path }
        }
    }

    impl Drop for NestedTempFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    /// issue #167 (second half): a nested `System()`/`Execute()` run
    /// builds its own independent `CpuCore`/`FlatMemory` via
    /// [`build_nested_runtime`] -- exercised directly here (rather than
    /// through [`run_nested_program`] itself) because that function's
    /// `i32` return collapses every construction failure *and* every
    /// runtime error to `-1`, which would make this fix unobservable at
    /// that boundary. [`build_nested_runtime`] factors out exactly the
    /// steps `run_nested_program` performs (including `Runtime::new`'s
    /// trap vectors, which this test is about), so this exercises the real nested-run construction path, not a
    /// re-implementation of it.
    #[test]
    fn nested_runtime_68060_no_fpu_gets_a_clean_trap_not_the_continuation_stub() {
        // A generic coprocessor-ID-1 F-line opcode, as its own first (and
        // only) instruction -- same encoding `volamos_core::backend`'s
        // and `volamos_core::dispatch`'s own tests use to drive an FPU
        // trap.
        let file = NestedTempFile::new("167", &[0xF2, 0x00, 0x00, 0x00]);
        let runtime = build_nested_runtime(
            &volamos_core::dosseg::ProgramSource::Host(file.path.clone()),
            b"\n",
            None,
            DEFAULT_STACK_SIZE,
            volamos_core::memmap::MemoryLayout::legacy_exact(1 << 20), // 1 MiB -- comfortably more than this tiny program needs
            CpuType::M68060,
            false,
            false,
            &InstrumentationOptions::default(),
            None,
            false,                                            // cache
            None,                                             // mem_wait
            Fpsp::Off,                                        // fpsp
            false,                                            // stack_report
            Net::Off,                                         // net
            false,                                            // libs_dir_override
            None,                                             // cpu_library
            &volamos_core::dispatch::SharedMounts::default(), // no disks
        );
        let mut runtime = runtime.expect("build_nested_runtime should succeed");

        let mut out = Vec::new();
        let result = runtime.run(&mut out, None);

        match result {
            Err(volamos_core::dispatch::RuntimeError::UnexpectedStop { reason, pc }) => {
                // the opcode words in the reason are read at pc
                assert_ne!(pc, volamos_core::dispatch::DEFAULT_TRAP_CODE_ADDR);
                assert_eq!(
                    reason,
                    "f200 0000: FPU instruction on 68060 with no FPU (exception vector 11)"
                );
            }
            other => panic!("expected a clean UnexpectedStop, got {other:?}"),
        }
    }

    #[test]
    fn var_flag_is_repeatable_and_keeps_everything_after_the_first_equals() {
        let opts = parse_args(args(&[
            "--var",
            "A=1",
            "--var=B=x=y",
            "--var",
            "EMPTY=",
            "prog",
        ]))
        .unwrap();
        assert_eq!(
            opts.vars,
            vec![
                ("A".to_string(), "1".to_string()),
                ("B".to_string(), "x=y".to_string()),
                ("EMPTY".to_string(), String::new()),
            ]
        );
        assert_eq!(opts.program, "prog");
    }

    #[test]
    fn var_flag_needs_a_name_and_an_equals() {
        for bad in ["NOEQUALS", "=value"] {
            let err = parse_args(args(&["--var", bad, "prog"])).unwrap_err();
            assert!(err.contains("--var expects NAME=VALUE"), "{bad}: {err}");
        }
    }

    #[test]
    fn grouped_short_flags_ending_in_a_value_flag_keep_program_363() {
        let opts = parse_args(args(&["-vV", "FOO:/tmp", "prog", "-x"])).unwrap();
        assert_eq!(opts.volumes, vec![("FOO".to_string(), "/tmp".into())]);
        assert_eq!(opts.program, "prog");
        assert_eq!(opts.guest_args, vec!["-x".to_string()]);

        let opts = parse_args(args(&["-sa", "X:FOO:", "prog"])).unwrap();
        assert_eq!(opts.program, "prog");
        assert_eq!(opts.assigns.len(), 1);

        // An attached value consumes nothing more.
        let opts = parse_args(args(&["-vVBAR:/tmp", "prog"])).unwrap();
        assert_eq!(opts.volumes, vec![("BAR".to_string(), "/tmp".into())]);
        assert_eq!(opts.program, "prog");
    }

    #[test]
    fn host_exit_code_never_turns_a_failing_guest_into_success_363() {
        assert_eq!(host_exit_code(0), 0);
        assert_eq!(host_exit_code(5), 5);
        assert_eq!(host_exit_code(20), 20);
        assert_eq!(host_exit_code(255), 255);
        // 256 and 512 have a zero low byte: `exit(256)` is a host success.
        assert_eq!(host_exit_code(256), 255);
        assert_eq!(host_exit_code(512), 255);
        assert_eq!(host_exit_code(-1), 255);
        assert_eq!(host_exit_code(0x1_0000 + 7), 7);
    }
}
