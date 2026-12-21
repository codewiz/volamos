//! Config-file support (GitHub issues #5 and #16): `~/.volamos`
//! supplies user-global defaults for the CLI's own "scaffolding" flags
//! (`-V`/`-a`/`--cwd`/`--auto-assign`/`--stack`/`--ram`/`--cpu`/`--fpu`/`--jit`/
//! `-v`/`-s`), so a repeated-use project doesn't need to retype them on
//! every invocation; a `.volamos` next to the launched binary (in
//! `<program>`'s own containing directory) overrides it, so a
//! toolchain installation (e.g. SAS/C with its multi-volume layout)
//! can be fully self-contained and invocable from anywhere; a
//! `.volamos` in the current directory overrides both for per-project
//! settings; an explicit CLI flag always wins over all three. No file
//! can set `<program>`/`[args...]` -- config files are scaffolding
//! only, never "what to run".
//!
//! **Grammar**: `KEY=VALUE` per line, blank lines and `#`-comment lines
//! ignored, whitespace around `=` trimmed. Keys mirror the CLI flags:
//! `VOLUME`/`ASSIGN` (repeatable, same `NAME:value` grammar as `-V`/
//! `-a`), `VAR` (repeatable, `NAME=VALUE` like `--var`, whitespace
//! around its own `=` trimmed too), `CWD`, `AUTO_ASSIGN`, `STACK`/`RAM`
//! (same `K`/`M`-suffixed syntax as the flags), `CPU`, `FPU`/`JIT`/`VERBOSE`/`SNOOP`/`DATE_ADVANCE`
//! (`true`/`false`), `DATE` (Unix seconds or an ISO date-time, issue #454), `TERM_ESCAPES`/`TERM_CHARSET` (`auto`/`on`/`off`), `KEY`
//! (repeatable, `HOSTKEY=AMIGAKEY` like `--key`). A repeated *singular* key within one file follows the same
//! "last one wins" rule repeating a CLI flag already has. Relative
//! `VOLUME`/`AUTO_ASSIGN` host directories resolve against **the
//! config file's own directory** (uniformly, for all three sources --
//! decided in issue #16), so a self-contained toolchain's `.volamos`
//! can say `VOLUME=LIB:lib` and mean "the `lib` subdirectory next to
//! me" regardless of invocation cwd. (A CLI-supplied relative path
//! still resolves against the process working directory, as before.
//! For the cwd `.volamos` the two rules coincide; for `~/.volamos`
//! this was a behavior change, flagged in the changelog.)
//!
//! **Precedence**: for a "repeatable" setting (`-V`/`-a`), entries from
//! every source all apply (nothing is dropped) -- see [`merge`]'s doc
//! for why concatenating `higher ++ lower` is exactly right here,
//! reusing [`volamos_core::vfs`]'s existing first-match-wins name
//! lookup rather than needing any change there. For every other
//! setting: CLI > cwd file > program-dir file > global file > built-in
//! default. (The program-dir file sits *below* the cwd file so a
//! project-local override still beats a toolchain's own defaults, and
//! *above* `~/.volamos` so a blanket home default can't silently
//! override what a toolchain declares it needs -- issue #16's
//! precedence rationale.) The same physical file is never loaded
//! twice: if two sources name the same file (cwd == program dir, or
//! either == `$HOME`), only the highest-precedence occurrence is
//! consulted -- see [`load_all`].
//!
//! **Choosing the files** (issue #457): `--config FILE` replaces the
//! three-file lookup with FILE alone, which must exist, and
//! `--no-config` reads nothing -- see [`ConfigSource`]. Both exist for
//! runs that must not depend on whoever's home directory or working
//! directory they happen in: tests, CI, and a bug report that has to
//! reproduce elsewhere.

use std::path::{Path, PathBuf};

use volamos_core::backend::CpuType;
use volamos_core::vfs::LazyVolume;

use crate::{parse_byte_size, parse_cpu_type, split_name_value, split_var};

/// A partial set of CLI-equivalent settings from one source (a config
/// file, or the CLI itself via [`crate::parse_args_raw`]) -- singular
/// fields are `None` when that source didn't set them; the two
/// repeatable fields are simply empty. See this module's own doc for
/// the full precedence/merge story.
#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct Overrides {
    pub(crate) verbose: Option<bool>,
    pub(crate) snoop: Option<bool>,
    pub(crate) volumes: Vec<(String, PathBuf)>,
    /// `DISK`/`-D`/`--disk` (issue #461): a disk image for `scsi.device`,
    /// repeatable. A relative image path anchors to the config file's own
    /// directory, like a `VOLUME` host directory.
    pub(crate) disks: Vec<volamos_core::diskimage::DiskImageSpec>,
    pub(crate) assigns: Vec<(String, Vec<String>)>,
    /// `VAR`/`--var`: repeatable like `volumes`/`assigns`, but merged
    /// the other way round -- see [`merge`].
    pub(crate) vars: Vec<(String, String)>,
    /// `READ_ONLY`/`--read-only`: volume and assign names the guest may
    /// not change (issue #455). Repeatable; every source's names apply.
    pub(crate) read_only: Vec<String>,
    /// `NO_SIDECARS`/`--no-sidecars`: volume and assign names (or `*`) that
    /// keep no `.uaem` metadata sidecars (issue #684). Repeatable; every
    /// source's names apply.
    pub(crate) no_sidecars: Vec<String>,
    /// `PATH`/`--path`: directories (Amiga paths) a bare command name is
    /// looked for in between the current directory and `C:`. Repeatable; a
    /// value may join several with `+`. A higher-priority source's
    /// directories come first.
    pub(crate) path: Vec<String>,
    /// `TIMEOUT`/`--timeout` (seconds of host time) and
    /// `MAX_INSTRUCTIONS`/`--max-instructions`: run limits (issue #453).
    pub(crate) timeout: Option<f64>,
    pub(crate) max_instructions: Option<u64>,
    /// `DATE`/`--date` (Unix seconds, issue #454) and `DATE_ADVANCE`/
    /// `--date-advance`: the guest's wall clock; see
    /// `volamos_core::dosdate::WallClock`.
    pub(crate) date: Option<i64>,
    pub(crate) date_advance: Option<bool>,
    pub(crate) cwd: Option<String>,
    pub(crate) auto_assign_root: Option<PathBuf>,
    pub(crate) stack_size: Option<u32>,
    pub(crate) ram_size: Option<u32>,
    /// Per-class RAM sizes (`--chip`/`--fast`/`--slow`/`--accel`/`--z3`,
    /// `CHIP=`/`FAST=`/`SLOW=`/`ACCEL=`/`Z3=`); `None` leaves that class
    /// at the CPU's default. See `volamos_core::memmap`.
    pub(crate) chip_size: Option<u32>,
    pub(crate) fast_size: Option<u32>,
    pub(crate) slow_size: Option<u32>,
    pub(crate) accel_size: Option<u32>,
    pub(crate) z3_size: Option<u32>,
    pub(crate) cpu_type: Option<CpuType>,
    pub(crate) fpu: Option<bool>,
    pub(crate) jit: Option<bool>,
    /// `TERM_ESCAPES`/`--term-escapes` and `TERM_CHARSET`/
    /// `--term-charset`: whether the guest's console output gets its
    /// control sequences translated, and its Latin-1 converted to UTF-8,
    /// for the host terminal. See [`TermSetting`].
    pub(crate) term_escapes: Option<TermSetting>,
    pub(crate) term_charset: Option<TermSetting>,
    /// `KEY`/`--key`: repeatable `HOSTKEY=AMIGAKEY` key mappings, applied
    /// in order, so merged like [`Self::vars`] (a higher source's come
    /// later and win).
    pub(crate) keys: Vec<String>,
    /// `--net[=MODE]`: enables `bsdsocket.library` (real host network
    /// access for the guest, or only to its loopback interface).
    /// Deliberately **not** a recognized `~/.volamos`/
    /// `.volamos` config key (see `crate::config`'s module doc and
    /// `volamos_core::bsdsocket`'s "Opt-in, not always-on" section) --
    /// granting real network access is a different trust boundary than
    /// every other config-file-controllable setting, so it must be typed
    /// explicitly on the command line every time, not silently inherited
    /// from a config file the invoker may not even remember exists.
    pub(crate) net: Option<crate::Net>,
    /// `DEFAULTS`/`--defaults`/`--no-defaults`: whether the built-in
    /// standard-volume defaults layer (issue #43 -- `SYS:`/`RAM:` and
    /// the standard assigns onto them, see [`built_in_defaults`])
    /// applies at all. `None` (unset by every source) means "on",
    /// resolved in [`crate::resolve`]. Unlike every other field here,
    /// only a real config file or CLI flag ever sets this one --
    /// [`built_in_defaults`]'s own `Overrides` never touches it, so
    /// there's no risk of the defaults layer somehow disabling itself.
    pub(crate) standard_volumes: Option<bool>,
    /// `VOLUMES_DIR`/`--volumes-dir`: overrides where the standard
    /// `SYS:` default volume lives on the host (default
    /// `~/.volamos.d/volumes`). Relative paths anchor to the setting
    /// config file's own directory, same as `VOLUME`/`AUTO_ASSIGN` --
    /// see [`anchor_relative_host_paths`].
    pub(crate) volumes_dir: Option<PathBuf>,
    /// Default volumes contributed by [`built_in_defaults`] -- see
    /// [`volamos_core::vfs::VfsConfig::lazy_volumes`]'s doc for what
    /// these actually do. Always empty for every other source (a real
    /// config file/CLI flag has no way to set this), so concatenating
    /// `higher ++ lower` on merge (matching `volumes`/`assigns`) is
    /// trivially correct: at most one layer -- the defaults one, always
    /// lowest-precedence -- ever contributes anything here.
    pub(crate) lazy_volumes: Vec<LazyVolume>,
    /// Host directories [`built_in_defaults`] wants removed once this
    /// run (and every nested run sharing its `VfsConfig`) is over --
    /// see [`volamos_core::vfs::VfsConfig::ephemeral_dirs`]'s doc for
    /// why this can't just be a `Drop` impl, and `main.rs`'s own use of
    /// [`crate::Options::ephemeral_dirs`]. Same "only the defaults layer
    /// ever sets this" reasoning as [`Self::lazy_volumes`].
    pub(crate) ephemeral_dirs: Vec<PathBuf>,
}

/// `auto`/`on`/`off`, for `--term-escapes`/`--term-charset` (issues
/// #426/#427): `auto` (the default) translates only when stdout is a
/// terminal -- and, for the character conversion, one on a UTF-8
/// locale -- so redirected output stays byte-exact; `on` always does,
/// for a pager or a test; `off` never does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum TermSetting {
    #[default]
    Auto,
    On,
    Off,
}

/// Parses a [`TermSetting`] (case-insensitive); `what` names the flag
/// or key for the error.
pub(crate) fn parse_term_setting(what: &str, s: &str) -> Result<TermSetting, String> {
    match s.to_ascii_lowercase().as_str() {
        "auto" => Ok(TermSetting::Auto),
        "on" => Ok(TermSetting::On),
        "off" => Ok(TermSetting::Off),
        _ => Err(format!("{what} expects auto, on or off, got {s:?}")),
    }
}

/// Parses a `true`/`false` value (case-insensitive), for the `FPU`/
/// `VERBOSE`/`SNOOP` config keys.
fn parse_bool(key: &str, s: &str) -> Result<bool, String> {
    match s.to_ascii_lowercase().as_str() {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(format!("{key} expects true or false, got {s:?}")),
    }
}

/// Parses one config file's contents (pure -- no I/O) into an
/// [`Overrides`]. Errors name the exact line number and problem, but
/// don't include the file path itself -- callers ([`load`]) prefix
/// that, since this function doesn't know it.
pub(crate) fn parse(source: &str) -> Result<Overrides, String> {
    let mut overrides = Overrides::default();

    for (index, raw_line) in source.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let lineno = index + 1;
        let (key, value) = line
            .split_once('=')
            .ok_or_else(|| format!("line {lineno}: expected KEY=VALUE, got {raw_line:?}"))?;
        let key = key.trim();
        let value = value.trim();
        let with_line = |e: String| format!("line {lineno}: {e}");

        match key.to_ascii_uppercase().as_str() {
            "VOLUME" => {
                let (name, hostdir) = split_name_value("VOLUME", value).map_err(with_line)?;
                overrides
                    .volumes
                    .push((name.to_string(), PathBuf::from(hostdir)));
            }
            "DISK" => {
                let spec =
                    volamos_core::diskimage::DiskImageSpec::parse(value).map_err(with_line)?;
                overrides.disks.push(spec);
            }
            "ASSIGN" => {
                let (name, targets) = split_name_value("ASSIGN", value).map_err(with_line)?;
                let targets: Vec<String> = targets.split('+').map(str::to_string).collect();
                overrides.assigns.push((name.to_string(), targets));
            }
            "READ_ONLY" => {
                let name = read_only_name(value).map_err(with_line)?;
                overrides.read_only.push(name);
            }
            "NO_SIDECARS" => {
                let name = no_sidecars_name(value).map_err(with_line)?;
                overrides.no_sidecars.push(name);
            }
            "PATH" => {
                overrides.path.push(path_dir(value).map_err(with_line)?);
            }
            "VAR" => {
                // Trimmed like the outer `KEY = VALUE`, so `VAR = A = 1`
                // sets `A` to `1` rather than `A ` to ` 1`.
                let (name, var_value) = split_var("VAR", value).map_err(with_line)?;
                let name = name.trim_end();
                if name.is_empty() {
                    return Err(with_line(format!("VAR expects NAME=VALUE, got {value:?}")));
                }
                overrides
                    .vars
                    .push((name.to_string(), var_value.trim_start().to_string()));
            }
            "TIMEOUT" => {
                overrides.timeout = Some(parse_timeout("TIMEOUT", value).map_err(with_line)?);
            }
            "MAX_INSTRUCTIONS" => {
                overrides.max_instructions =
                    Some(parse_instruction_count("MAX_INSTRUCTIONS", value).map_err(with_line)?);
            }
            "DATE" => overrides.date = Some(parse_date("DATE", value).map_err(with_line)?),
            "DATE_ADVANCE" => {
                overrides.date_advance =
                    Some(parse_bool("DATE_ADVANCE", value).map_err(with_line)?);
            }
            "CWD" => overrides.cwd = Some(value.to_string()),
            "AUTO_ASSIGN" => overrides.auto_assign_root = Some(PathBuf::from(value)),
            "STACK" => {
                overrides.stack_size = Some(parse_byte_size("STACK", value).map_err(with_line)?);
            }
            "RAM" => {
                overrides.ram_size = Some(parse_byte_size("RAM", value).map_err(with_line)?);
            }
            "CHIP" => {
                overrides.chip_size = Some(parse_byte_size("CHIP", value).map_err(with_line)?)
            }
            "FAST" => {
                overrides.fast_size = Some(parse_byte_size("FAST", value).map_err(with_line)?)
            }
            "SLOW" => {
                overrides.slow_size = Some(parse_byte_size("SLOW", value).map_err(with_line)?)
            }
            "ACCEL" => {
                overrides.accel_size = Some(parse_byte_size("ACCEL", value).map_err(with_line)?);
            }
            "Z3" => overrides.z3_size = Some(parse_byte_size("Z3", value).map_err(with_line)?),
            "CPU" => overrides.cpu_type = Some(parse_cpu_type(value).map_err(with_line)?),
            "FPU" => overrides.fpu = Some(parse_bool("FPU", value).map_err(with_line)?),
            "JIT" => overrides.jit = Some(parse_bool("JIT", value).map_err(with_line)?),
            "VERBOSE" => overrides.verbose = Some(parse_bool("VERBOSE", value).map_err(with_line)?),
            "SNOOP" => overrides.snoop = Some(parse_bool("SNOOP", value).map_err(with_line)?),
            "TERM_ESCAPES" => {
                overrides.term_escapes =
                    Some(parse_term_setting("TERM_ESCAPES", value).map_err(with_line)?);
            }
            "KEY" => {
                volamos_core::termin::KeyMap::default()
                    .set(value)
                    .map_err(|e| with_line(format!("KEY {value}: {e}")))?;
                overrides.keys.push(value.to_string());
            }
            "TERM_CHARSET" => {
                overrides.term_charset =
                    Some(parse_term_setting("TERM_CHARSET", value).map_err(with_line)?);
            }
            "DEFAULTS" => {
                overrides.standard_volumes = Some(parse_bool("DEFAULTS", value).map_err(with_line)?)
            }
            "VOLUMES_DIR" => overrides.volumes_dir = Some(PathBuf::from(value)),
            other => return Err(with_line(format!("unknown key {other:?}"))),
        }
    }

    Ok(overrides)
}

impl Overrides {
    /// Whether any of the per-class RAM sizes is set.
    pub(crate) fn has_region_sizes(&self) -> bool {
        [
            self.chip_size,
            self.fast_size,
            self.slow_size,
            self.accel_size,
            self.z3_size,
        ]
        .iter()
        .any(Option::is_some)
    }
}

/// Merges two layers, `higher` taking precedence over `lower`. For a
/// singular field, `higher`'s value wins if set, else `lower`'s. For
/// the repeatable `volumes`/`assigns` fields, both sources' entries are
/// concatenated `higher ++ lower` -- [`volamos_core::vfs::Vfs`]'s
/// `lookup_volume`/`lookup_assign` resolve a name via the *first*
/// matching entry in the list, so putting `higher`'s entries first
/// means a `NAME:` present in both layers resolves to `higher`'s
/// mapping, while a `NAME:` present in only one layer is unaffected --
/// exactly "override on conflict, otherwise both apply" without any
/// special-casing here or in `volamos-core`.
///
/// `vars` concatenates the other way, `lower ++ higher`: they are
/// applied in order with `SetVar` semantics, so the *last* entry for a
/// name wins. That puts a higher source's value last, and keeps "repeat
/// the flag, the last one wins" within one source.
///
/// The memory map has one exception to the plain field-by-field rule:
/// see the `ram_size` comment in the body.
pub(crate) fn merge(higher: Overrides, lower: Overrides) -> Overrides {
    // Computed up front: the struct literal below moves fields out of
    // `higher` one by one.
    let higher_regions = higher.has_region_sizes();
    let higher_ram = higher.ram_size.is_some();
    // A region size from the lower source, dropped when the higher one
    // chose the total-RAM spelling instead.
    let layer_region = |h: Option<u32>, l: Option<u32>| -> Option<u32> {
        if higher_ram && !higher_regions {
            None
        } else {
            h.or(l)
        }
    };

    Overrides {
        verbose: higher.verbose.or(lower.verbose),
        snoop: higher.snoop.or(lower.snoop),
        volumes: higher.volumes.into_iter().chain(lower.volumes).collect(),
        disks: higher.disks.into_iter().chain(lower.disks).collect(),
        assigns: higher.assigns.into_iter().chain(lower.assigns).collect(),
        vars: lower.vars.into_iter().chain(higher.vars).collect(),
        read_only: lower
            .read_only
            .into_iter()
            .chain(higher.read_only)
            .collect(),
        no_sidecars: lower
            .no_sidecars
            .into_iter()
            .chain(higher.no_sidecars)
            .collect(),
        path: higher.path.into_iter().chain(lower.path).collect(),
        timeout: higher.timeout.or(lower.timeout),
        max_instructions: higher.max_instructions.or(lower.max_instructions),
        date: higher.date.or(lower.date),
        date_advance: higher.date_advance.or(lower.date_advance),
        cwd: higher.cwd.or(lower.cwd),
        auto_assign_root: higher.auto_assign_root.or(lower.auto_assign_root),
        stack_size: higher.stack_size.or(lower.stack_size),
        // `--ram` (total RAM) and the per-class sizes are two spellings of
        // one setting (the memory map) and may not be mixed. When they
        // come from *different* sources the higher-precedence one
        // replaces the lower's whole spelling -- a `--fast 4M` on the
        // command line overrides a `RAM=16M` in `.volamos` rather than
        // colliding with it -- so only a single source setting both is
        // still an error (reported when the layout is resolved).
        ram_size: if higher_regions && !higher_ram {
            None
        } else {
            higher.ram_size.or(lower.ram_size)
        },
        chip_size: layer_region(higher.chip_size, lower.chip_size),
        fast_size: layer_region(higher.fast_size, lower.fast_size),
        slow_size: layer_region(higher.slow_size, lower.slow_size),
        accel_size: layer_region(higher.accel_size, lower.accel_size),
        z3_size: layer_region(higher.z3_size, lower.z3_size),
        cpu_type: higher.cpu_type.or(lower.cpu_type),
        fpu: higher.fpu.or(lower.fpu),
        jit: higher.jit.or(lower.jit),
        term_escapes: higher.term_escapes.or(lower.term_escapes),
        term_charset: higher.term_charset.or(lower.term_charset),
        keys: lower.keys.into_iter().chain(higher.keys).collect(),
        // net is deliberately CLI-only (see Overrides::net's doc) -- a
        // config file layer's `net` is always None, so this is really
        // just "the CLI's own value passes through unchanged", not a
        // real merge.
        net: higher.net.or(lower.net),
        standard_volumes: higher.standard_volumes.or(lower.standard_volumes),
        volumes_dir: higher.volumes_dir.or(lower.volumes_dir),
        // Only built_in_defaults() ever populates these (see their own
        // docs), so this concatenation never actually combines two
        // real sources' worth of data -- it's here purely so this
        // layer can flow through the same merge chain as everything
        // else, with no special-casing in main.rs.
        lazy_volumes: higher
            .lazy_volumes
            .into_iter()
            .chain(lower.lazy_volumes)
            .collect(),
        ephemeral_dirs: higher
            .ephemeral_dirs
            .into_iter()
            .chain(lower.ephemeral_dirs)
            .collect(),
    }
}

/// `~/.volamos`, if `$HOME` is set.
fn global_path() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".volamos"))
}

/// `./.volamos`, relative to volamos's own process working directory.
fn local_path() -> Option<PathBuf> {
    std::env::current_dir().ok().map(|dir| dir.join(".volamos"))
}

/// `<program-dir>/.volamos`: a `.volamos` next to the binary being
/// launched, i.e. in `program`'s own containing directory (issue #16).
/// `None` for a bare program name with no directory part at all
/// (`volamos sc ...`) -- its containing directory is the process cwd,
/// which the cwd `.volamos` source already covers at higher
/// precedence.
fn program_dir_path(program: &str) -> Option<PathBuf> {
    let parent = Path::new(program).parent()?;
    if parent.as_os_str().is_empty() {
        return None;
    }
    Some(parent.join(".volamos"))
}

/// Re-anchors the relative host paths in one file's [`Overrides`]
/// (`VOLUME` host directories and `AUTO_ASSIGN`) onto `base`, the
/// config file's own directory -- the issue #16 resolution rule, applied
/// uniformly to every config source. Absolute paths pass through
/// untouched. Amiga-side paths (`ASSIGN` targets, `CWD`) aren't host
/// paths and are never anchored.
fn anchor_relative_host_paths(overrides: &mut Overrides, base: &Path) {
    for (_, hostdir) in &mut overrides.volumes {
        if hostdir.is_relative() {
            *hostdir = base.join(&*hostdir);
        }
    }
    for disk in &mut overrides.disks {
        if disk.path.is_relative() {
            disk.path = base.join(&disk.path);
        }
    }
    if let Some(root) = &mut overrides.auto_assign_root
        && root.is_relative()
    {
        *root = base.join(&*root);
    }
    if let Some(dir) = &mut overrides.volumes_dir
        && dir.is_relative()
    {
        *dir = base.join(&*dir);
    }
}

/// Loads and parses one config file, re-anchoring its relative host
/// paths onto the file's own directory (see
/// [`anchor_relative_host_paths`]). `Ok(None)` means the file simply
/// doesn't exist -- the common case, since most users won't have one --
/// not an error; any other read failure, or a parse error, is reported
/// with `path` prefixed onto the underlying message.
fn load(path: &Path) -> Result<Option<Overrides>, String> {
    match std::fs::read_to_string(path) {
        Ok(source) => {
            let mut overrides = parse(&source).map_err(|e| format!("{}: {e}", path.display()))?;
            if let Some(dir) = path.parent() {
                anchor_relative_host_paths(&mut overrides, dir);
            }
            Ok(Some(overrides))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("couldn't read {}: {e}", path.display())),
    }
}

/// Loads `./.volamos`, `<program-dir>/.volamos`, and `~/.volamos` (any
/// or all may be absent) and merges them in that precedence order --
/// cwd over program dir over home, per this module's own doc. The same
/// physical file is loaded at most once even when two sources name it
/// (cwd equals program dir, or either equals `$HOME`) -- candidates
/// are compared by canonicalized path, and only the highest-precedence
/// occurrence is kept, so its repeatable `VOLUME`/`ASSIGN` entries
/// aren't duplicated. The result still needs merging against the CLI's
/// own [`Overrides`] (CLI wins over every file) -- see [`merge`] and
/// `crate::main`.
pub(crate) fn load_all(program: &str) -> Result<Overrides, String> {
    // Highest precedence first.
    load_candidates([local_path(), program_dir_path(program), global_path()])
}

/// Which config files a run reads: `--config`/`--no-config` from the
/// command line, or neither.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ConfigSource {
    /// The usual three-file lookup, [`load_all`].
    Lookup,
    /// `--config FILE`: this file alone. Being named explicitly, a
    /// missing one is an error rather than an absent source.
    File(PathBuf),
    /// `--no-config`: no file at all.
    None,
}

/// Loads the config files `source` selects, for `program`.
pub(crate) fn load_from(source: &ConfigSource, program: &str) -> Result<Overrides, String> {
    match source {
        ConfigSource::Lookup => load_all(program),
        ConfigSource::File(path) => match load(path)? {
            Some(overrides) => Ok(overrides),
            None => Err(format!("config file {} doesn't exist", path.display())),
        },
        ConfigSource::None => Ok(Overrides::default()),
    }
}

/// [`load_all`]'s environment-free core: loads and merges candidate
/// config-file paths given highest-precedence first (a `None` slot is a
/// source that couldn't even name a path, e.g. no `$HOME`), skipping
/// any candidate that names the same physical file as an
/// already-loaded, higher-precedence one.
fn load_candidates(candidates: [Option<PathBuf>; 3]) -> Result<Overrides, String> {
    let mut seen: Vec<PathBuf> = Vec::new();
    let mut merged = Overrides::default();
    for path in candidates.into_iter().flatten() {
        // Identity for dedup: the canonicalized path where the file
        // exists (canonicalize fails for a nonexistent file, which can
        // never collide with anything real anyway -- fall back to the
        // path as spelled).
        let identity = path.canonicalize().unwrap_or_else(|_| path.clone());
        if seen.contains(&identity) {
            continue;
        }
        seen.push(identity);
        let layer = load(&path)?.unwrap_or_default();
        // Earlier candidates are higher precedence, so the running
        // merge is always `higher` over each new, lower layer.
        merged = merge(merged, layer);
    }
    Ok(merged)
}

/// `~/.volamos.d/volumes`, if `$HOME` is set -- the default base
/// directory for [`built_in_defaults`]'s persistent `SYS:` volume when
/// no `VOLUMES_DIR`/`--volumes-dir` override is given. Not
/// `~/.volamos/volumes`: `~/.volamos` is itself a *file* (the global
/// config), so a directory can't share that name.
fn default_volumes_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".volamos.d").join("volumes"))
}

/// A unique, per-process host directory under the OS temp directory,
/// for the ephemeral `RAM:` default (issue #43's own follow-up note on
/// why this must never be a fixed path: two concurrent volamos
/// instances sharing one `RAM:` would clash, and worse, one instance's
/// normal-exit cleanup would delete files a still-running sibling
/// instance is using). `std::process::id()` alone isn't quite enough
/// (pids get reused over a long-running host's uptime), so this also
/// mixes in a nanosecond timestamp -- cheap, dependency-free uniqueness
/// matching what vamos's own `tempfile.mkdtemp`-based approach
/// (`amitools/vamos/path/volume.py`'s `_create_temp`) achieves via the
/// `tempfile` crate, without pulling that crate in for one call site.
/// Only the *name* is decided here -- nothing is created on the host
/// yet (see [`built_in_defaults`]'s own doc for why).
fn unique_ram_dir() -> PathBuf {
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!("volamos-ram-{pid}-{nanos}"))
}

/// Builds the built-in standard-volume defaults layer (issue #43): a
/// `SYS:` volume plus the standard `C:`/`S:`/`LIBS:`/`DEVS:`/`ENVARC:`
/// assigns onto it, and an ephemeral, per-process `RAM:` volume plus
/// `T:`/`ENV:` assigns onto *that* -- `RAM:env` matches the real
/// AmigaOS convention `volamos_core::dosvar`'s own module doc already
/// notes for `ENV:` ("conventionally `RAM:env`"). Deliberately **not**
/// vamos's broader auto-assign machinery, which makes *any* name
/// resolve somewhere: these are the only names real AmigaOS itself
/// defines, so a genuinely unknown/typo'd volume name still fails
/// loudly rather than silently succeeding against a directory nobody
/// asked for.
///
/// Every directory here is created lazily, on first actual use, not by
/// this function -- see [`volamos_core::vfs::LazyVolume`]. This
/// function itself does no I/O at all beyond `$HOME`/temp-dir path
/// lookups: a `volamos hello` that never touches the filesystem must
/// leave nothing behind on disk, and `RAM:`'s unique name must be
/// decided exactly once per process regardless of whether the guest
/// ever uses it.
///
/// `volumes_dir` is the resolved `VOLUMES_DIR`/`--volumes-dir`
/// override, if any (already anchored/absolute by the time it reaches
/// here via [`anchor_relative_host_paths`]); `None` means "use
/// [`default_volumes_dir`]". If neither is available (no `$HOME` and
/// no override), the `SYS:`-anchored defaults -- and everything hung
/// off it (`C:`/`S:`/`LIBS:`/`DEVS:`/`ENVARC:`) -- are skipped
/// entirely, but `RAM:`/`T:`/`ENV:` are still installed, since they
/// only need the OS temp directory, which is always available.
///
/// Returns the `Overrides` layer to merge in at the lowest precedence
/// (its own `lazy_volumes`/`ephemeral_dirs` fields carry the
/// directory-creation/cleanup bookkeeping alongside the ordinary
/// `volumes`/`assigns`/`cwd` settings, so no separate return value is
/// needed) -- see `crate::Options::ephemeral_dirs` for how `main.rs`
/// uses the latter.
pub(crate) fn built_in_defaults(volumes_dir: Option<PathBuf>) -> Overrides {
    let mut overrides = Overrides::default();

    if let Some(dir) = volumes_dir.or_else(default_volumes_dir) {
        let sys_root = dir.join("sys");
        overrides
            .volumes
            .push(("SYS".to_string(), sys_root.clone()));
        for (name, target) in [
            ("C", "SYS:C"),
            ("S", "SYS:S"),
            ("LIBS", "SYS:Libs"),
            ("DEVS", "SYS:Devs"),
            ("ENVARC", "SYS:Prefs/Env-Archive"),
        ] {
            overrides
                .assigns
                .push((name.to_string(), vec![target.to_string()]));
        }
        // No `cwd` here: a default `cwd = "SYS:"` made the "first `-V`
        // volume's root" rule in `default_cwd` unreachable, so `-V
        // W:<dir> prog` started in the built-in `SYS:` instead of `W:`
        // (issue #363). With no `-V` the first volume is `SYS:` anyway.
        overrides.lazy_volumes.push(LazyVolume {
            companions: vec![
                sys_root.join("C"),
                sys_root.join("S"),
                sys_root.join("Libs"),
                sys_root.join("Devs"),
                sys_root.join("Prefs").join("Env-Archive"),
            ],
            root: sys_root,
        });
    }

    let ram_root = unique_ram_dir();
    overrides
        .volumes
        .push(("RAM".to_string(), ram_root.clone()));
    overrides
        .assigns
        .push(("T".to_string(), vec!["RAM:T".to_string()]));
    overrides
        .assigns
        .push(("ENV".to_string(), vec!["RAM:env".to_string()]));
    overrides.lazy_volumes.push(LazyVolume {
        companions: vec![ram_root.join("T"), ram_root.join("env")],
        root: ram_root.clone(),
    });
    overrides.ephemeral_dirs.push(ram_root);

    overrides
}

/// Parses a `TIMEOUT`/`--timeout` value (`key` names it in errors): a
/// positive number of seconds, fractions allowed (`30`, `0.5`).
pub(crate) fn parse_timeout(key: &str, value: &str) -> Result<f64, String> {
    match value.trim().parse::<f64>() {
        Ok(secs) if secs.is_finite() && secs > 0.0 && secs <= 1e9 => Ok(secs),
        _ => Err(format!(
            "{key} expects a positive number of seconds, got {value:?}"
        )),
    }
}

/// 1978-01-01T00:00:00Z as Unix seconds.
pub(crate) const AMIGA_EPOCH_UNIX_SECS: i64 = (8 * 365 + 2) * 86_400;

/// Parses a `DATE`/`--date` value (`key` names it in errors) to Unix
/// seconds: a plain number of seconds since 1970-01-01 UTC (what
/// `SOURCE_DATE_EPOCH` holds), or an ISO date and time, `2026-01-31`,
/// `2026-01-31T12:30` or `2026-01-31T12:30:45` (a space may stand for the
/// `T`, a trailing `Z` is allowed). An ISO value is UTC, and so is what
/// the guest's clock then shows (see `volamos_core::dosdate::WallClock`).
/// The date must be from 1978 to early 2114, which is what a
/// `ULONG` count of seconds since 1978 can hold.
pub(crate) fn parse_date(key: &str, value: &str) -> Result<i64, String> {
    let error = || {
        format!(
            "{key} expects Unix seconds or an ISO date such as 2026-01-31T12:30:45, got {value:?}"
        )
    };
    let v = value.trim();
    let secs = if !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()) {
        v.parse::<i64>().map_err(|_| error())?
    } else {
        let v = v.strip_suffix(['Z', 'z']).unwrap_or(v);
        let (date, time) = match v.split_once(['T', 't', ' ']) {
            Some((d, t)) => (d, Some(t)),
            None => (v, None),
        };
        let number = |s: &str, digits: usize| -> Option<i64> {
            (s.len() == digits && s.bytes().all(|b| b.is_ascii_digit()))
                .then(|| s.parse().ok())
                .flatten()
        };
        let mut d = date.split('-');
        let (Some(y), Some(mo), Some(da), None) = (d.next(), d.next(), d.next(), d.next()) else {
            return Err(error());
        };
        let (y, mo, da) = (
            number(y, 4).ok_or_else(error)?,
            number(mo, 2).ok_or_else(error)?,
            number(da, 2).ok_or_else(error)?,
        );
        let mut t = time.unwrap_or("00:00:00").split(':');
        let (h, mi) = (t.next().unwrap_or(""), t.next().ok_or_else(error)?);
        let s = t.next().unwrap_or("00");
        if t.next().is_some() {
            return Err(error());
        }
        let (h, mi, s) = (
            number(h, 2).ok_or_else(error)?,
            number(mi, 2).ok_or_else(error)?,
            number(s, 2).ok_or_else(error)?,
        );
        if !(1..=12).contains(&mo)
            || !(1..=days_in_month(y, mo)).contains(&da)
            || h > 23
            || mi > 59
            || s > 59
        {
            return Err(error());
        }
        days_from_civil(y, mo, da) * 86_400 + h * 3600 + mi * 60 + s
    };
    // 1978-01-01 and a ULONG of seconds after it (to February 2114).
    let first = AMIGA_EPOCH_UNIX_SECS;
    if !(first..=first + i64::from(u32::MAX)).contains(&secs) {
        return Err(format!(
            "{key} is outside what an Amiga clock holds (1978 to 2114), got {value:?}"
        ));
    }
    Ok(secs)
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Days from 1970-01-01 to a proleptic Gregorian date (H. Hinnant's
/// `days_from_civil`).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Parses a `MAX_INSTRUCTIONS`/`--max-instructions` value (`key` names
/// it in errors): a positive count, optionally with a decimal `K`, `M`
/// or `G` suffix (thousand, million, billion), as in `500M`.
pub(crate) fn parse_instruction_count(key: &str, value: &str) -> Result<u64, String> {
    let error =
        || format!("{key} expects a positive instruction count such as 500M, got {value:?}");
    let value = value.trim();
    let (digits, scale) = match value.as_bytes().last() {
        Some(b'k' | b'K') => (&value[..value.len() - 1], 1_000),
        Some(b'm' | b'M') => (&value[..value.len() - 1], 1_000_000),
        Some(b'g' | b'G') => (&value[..value.len() - 1], 1_000_000_000),
        _ => (value, 1),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(error());
    }
    match digits
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(scale))
    {
        Some(n) if n > 0 => Ok(n),
        _ => Err(error()),
    }
}

/// A `PATH`/`--path` value: one Amiga directory path. (Not split on `+`:
/// it is a legal character in an Amiga name, and the key is repeatable.)
pub(crate) fn path_dir(value: &str) -> Result<String, String> {
    let dir = value.trim();
    if dir.is_empty() {
        return Err(format!("PATH expects a directory path, got {value:?}"));
    }
    Ok(dir.to_string())
}

/// A `READ_ONLY`/`--read-only` value: a volume or assign name, with or
/// without its trailing `:` (`SRC` and `SRC:` are the same).
pub(crate) fn read_only_name(value: &str) -> Result<String, String> {
    let name = value.trim().trim_end_matches(':');
    if name.is_empty() || name.contains(':') || name.contains('/') {
        return Err(format!(
            "READ_ONLY expects a volume or assign NAME, got {value:?}"
        ));
    }
    Ok(name.to_string())
}

/// A `NO_SIDECARS`/`--no-sidecars` value: a volume or assign name (as for
/// `READ_ONLY`), or `*` for every one.
pub(crate) fn no_sidecars_name(value: &str) -> Result<String, String> {
    let name = value.trim().trim_end_matches(':');
    if name == volamos_core::vfs::ALL_NAMES {
        return Ok(name.to_string());
    }
    read_only_name(value)
        .map_err(|_| format!("NO_SIDECARS expects a volume or assign NAME or *, got {value:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_limit_keys_parse_and_the_higher_source_wins() {
        let file = parse("TIMEOUT=2.5\nMAX_INSTRUCTIONS=500M\n").unwrap();
        assert_eq!(file.timeout, Some(2.5));
        assert_eq!(file.max_instructions, Some(500_000_000));
        let cli = Overrides {
            max_instructions: Some(7),
            ..Default::default()
        };
        let merged = merge(cli, file);
        assert_eq!(merged.timeout, Some(2.5));
        assert_eq!(merged.max_instructions, Some(7));
    }

    #[test]
    fn dates_parse_as_unix_seconds_or_iso_utc_and_must_fit_an_amiga_clock() {
        // 2023-11-14T22:13:20Z is the well-known 1700000000.
        assert_eq!(parse_date("D", "1700000000"), Ok(1_700_000_000));
        assert_eq!(parse_date("D", "2023-11-14T22:13:20"), Ok(1_700_000_000));
        assert_eq!(parse_date("D", "2023-11-14 22:13:20Z"), Ok(1_700_000_000));
        assert_eq!(parse_date("D", "2023-11-14T22:13"), Ok(1_699_999_980));
        assert_eq!(parse_date("D", "2023-11-14"), Ok(1_699_920_000));
        // A leap day, and the first moment of the Amiga epoch.
        assert_eq!(parse_date("D", "2024-02-29"), Ok(1_709_164_800));
        assert_eq!(parse_date("D", "1978-01-01"), Ok(252_460_800));
        for bad in [
            "",
            "soon",
            "2023-13-01",
            "2023-02-29",
            "2023-11-14T25:00",
            "2023-11-14T22",
            "2023-11-14T22:13:20:01",
            "23-11-14",
            "2023-11",
            "-5",
            "1.5",
            "1977-12-31",
            "1900-01-01",
            "2115-01-01",
            "99999999999999999999",
        ] {
            assert!(parse_date("D", bad).is_err(), "{bad:?}");
        }
        assert!(parse("DATE=yesterday").unwrap_err().contains("DATE"));
    }

    #[test]
    fn date_keys_parse_and_the_higher_source_wins() {
        let file = parse("DATE=2023-11-14\nDATE_ADVANCE=true\n").unwrap();
        assert_eq!(file.date, Some(1_699_920_000));
        assert_eq!(file.date_advance, Some(true));
        let cli = Overrides {
            date: Some(1_700_000_000),
            ..Default::default()
        };
        let merged = merge(cli, file);
        assert_eq!(merged.date, Some(1_700_000_000));
        assert_eq!(merged.date_advance, Some(true));
    }

    #[test]
    fn run_limit_values_must_be_positive_and_well_formed() {
        assert_eq!(parse_instruction_count("K", "12k"), Ok(12_000));
        assert_eq!(parse_instruction_count("K", "3G"), Ok(3_000_000_000));
        assert_eq!(parse_instruction_count("K", "42"), Ok(42));
        for bad in ["", "0", "M", "-5", "1.5M", "12x", "99999999999G"] {
            assert!(parse_instruction_count("K", bad).is_err(), "{bad:?}");
        }
        assert_eq!(parse_timeout("T", "0.25"), Ok(0.25));
        for bad in ["", "0", "-1", "inf", "NaN", "soon"] {
            assert!(parse_timeout("T", bad).is_err(), "{bad:?}");
        }
        assert!(parse("TIMEOUT=0").unwrap_err().contains("TIMEOUT"));
    }

    #[test]
    fn empty_source_yields_no_overrides() {
        assert_eq!(parse("").unwrap(), Overrides::default());
    }

    #[test]
    fn comments_and_blank_lines_are_ignored() {
        let overrides = parse("\n# a comment\n   \n# STACK=999\n").unwrap();
        assert_eq!(overrides, Overrides::default());
    }

    #[test]
    fn whitespace_around_key_and_value_is_trimmed() {
        let overrides = parse("  STACK = 256K  \n").unwrap();
        assert_eq!(overrides.stack_size, Some(256 * 1024));
    }

    #[test]
    fn path_lines_add_command_directories_in_order_and_higher_sources_come_first() {
        let file = parse("PATH=SYS:Tools\nPATH=WORK:C++/bin\nPATH = SC:C\n").unwrap();
        assert_eq!(file.path, ["SYS:Tools", "WORK:C++/bin", "SC:C"]);
        let cli = parse("PATH=T:mine\n").unwrap();
        // The CLI is the higher source: its directories are searched first.
        assert_eq!(
            merge(cli, file).path,
            ["T:mine", "SYS:Tools", "WORK:C++/bin", "SC:C"]
        );
        let err = parse("PATH=  \n").unwrap_err();
        assert!(
            err.to_string().contains("PATH expects a directory path"),
            "{err}"
        );
    }

    #[test]
    fn every_key_parses() {
        let source = "VOLUME=SYS:/host/sys\n\
                       ASSIGN=LIBS:SYS:libsA+SYS:libsB\n\
                       PATH=SYS:Tools\n\
                       CWD=SYS:\n\
                       AUTO_ASSIGN=/host/auto\n\
                       STACK=256K\n\
                       RAM=32M\n\
                       CPU=68020\n\
                       FPU=true\n\
                       VERBOSE=false\n\
                       SNOOP=true\n";
        let overrides = parse(source).unwrap();
        assert_eq!(
            overrides.volumes,
            vec![("SYS".to_string(), PathBuf::from("/host/sys"))]
        );
        assert_eq!(
            overrides.assigns,
            vec![(
                "LIBS".to_string(),
                vec!["SYS:libsA".to_string(), "SYS:libsB".to_string()]
            )]
        );
        assert_eq!(overrides.path, ["SYS:Tools"]);
        assert_eq!(overrides.cwd, Some("SYS:".to_string()));
        assert_eq!(
            overrides.auto_assign_root,
            Some(PathBuf::from("/host/auto"))
        );
        assert_eq!(overrides.stack_size, Some(256 * 1024));
        assert_eq!(overrides.ram_size, Some(32 * 1024 * 1024));
        assert_eq!(overrides.cpu_type, Some(CpuType::M68020));
        assert_eq!(overrides.fpu, Some(true));
        assert_eq!(overrides.verbose, Some(false));
        assert_eq!(overrides.snoop, Some(true));
    }

    #[test]
    fn memory_map_keys_parse_with_size_suffixes() {
        let overrides = parse("CHIP=1M\nFAST=4M\nSLOW=512K\nACCEL=16M\nZ3=128M\n").unwrap();
        assert_eq!(overrides.chip_size, Some(1024 * 1024));
        assert_eq!(overrides.fast_size, Some(4 * 1024 * 1024));
        assert_eq!(overrides.slow_size, Some(512 * 1024));
        assert_eq!(overrides.accel_size, Some(16 * 1024 * 1024));
        assert_eq!(overrides.z3_size, Some(128 * 1024 * 1024));
        assert!(overrides.has_region_sizes());
        assert!(!Overrides::default().has_region_sizes());
        // 0 is a legal size: it removes a class.
        assert_eq!(parse("SLOW=0\n").unwrap().slow_size, Some(0));
        let err = parse("FAST=12Q\n").unwrap_err();
        assert!(err.contains("FAST") && err.contains("line 1"), "{err}");
    }

    #[test]
    fn region_sizes_merge_per_class_higher_first() {
        let higher = Overrides {
            fast_size: Some(1),
            ..Overrides::default()
        };
        let lower = Overrides {
            fast_size: Some(2),
            slow_size: Some(3),
            z3_size: Some(4),
            ..Overrides::default()
        };
        let merged = merge(higher, lower);
        assert_eq!(merged.fast_size, Some(1), "higher wins per class");
        assert_eq!(merged.slow_size, Some(3), "unset classes fall through");
        assert_eq!(merged.z3_size, Some(4));
    }

    #[test]
    fn a_higher_source_choosing_one_ram_spelling_replaces_the_lowers_other() {
        let ram = Overrides {
            ram_size: Some(16 * 1024 * 1024),
            ..Overrides::default()
        };
        let regions = Overrides {
            fast_size: Some(4 * 1024 * 1024),
            ..Overrides::default()
        };
        // `--fast 4M` on the command line over `RAM=16M` in a config
        // file: the command line wins outright, no conflict.
        let merged = merge(regions.clone(), ram.clone());
        assert_eq!(merged.ram_size, None);
        assert_eq!(merged.fast_size, Some(4 * 1024 * 1024));
        // And the other way round: `--ram 8M` over a config's `FAST=`.
        let merged = merge(ram.clone(), regions.clone());
        assert_eq!(merged.ram_size, Some(16 * 1024 * 1024));
        assert!(!merged.has_region_sizes());
        // A single source that sets both keeps both (an error later).
        let both = merge(
            Overrides {
                ram_size: Some(1),
                fast_size: Some(2),
                ..Overrides::default()
            },
            Overrides::default(),
        );
        assert!(both.ram_size.is_some() && both.fast_size.is_some());
    }

    #[test]
    fn key_is_case_insensitive() {
        let overrides = parse("stack=1K\n").unwrap();
        assert_eq!(overrides.stack_size, Some(1024));
    }

    #[test]
    fn volume_is_repeatable() {
        let overrides = parse("VOLUME=SYS:/host/sys\nVOLUME=WORK:/host/work\n").unwrap();
        assert_eq!(
            overrides.volumes,
            vec![
                ("SYS".to_string(), PathBuf::from("/host/sys")),
                ("WORK".to_string(), PathBuf::from("/host/work")),
            ]
        );
    }

    #[test]
    fn var_is_repeatable_and_splits_at_the_first_equals() {
        let overrides = parse("VAR=A=1\nVAR = B = x=y\nVAR=EMPTY=\n").unwrap();
        assert_eq!(
            overrides.vars,
            vec![
                ("A".to_string(), "1".to_string()),
                ("B".to_string(), "x=y".to_string()),
                ("EMPTY".to_string(), String::new()),
            ]
        );
    }

    #[test]
    fn malformed_var_is_an_error() {
        let err = parse("VAR=NOEQUALS\n").unwrap_err();
        assert!(
            err.contains("line 1") && err.contains("VAR expects NAME=VALUE"),
            "{err}"
        );
        assert!(parse("VAR==value\n").is_err());
        let err = parse("VAR =  = value\n").unwrap_err();
        assert!(err.contains("got \"= value\""), "{err}");
    }

    #[test]
    fn merge_puts_higher_vars_last_so_they_win() {
        let higher = Overrides {
            vars: vec![("V".to_string(), "cli".to_string())],
            ..Overrides::default()
        };
        let lower = Overrides {
            vars: vec![
                ("V".to_string(), "file".to_string()),
                ("W".to_string(), "file".to_string()),
            ],
            ..Overrides::default()
        };
        // Applied in order with SetVar semantics: V ends up "cli", W
        // (only in the lower source) still applies.
        assert_eq!(
            merge(higher, lower).vars,
            vec![
                ("V".to_string(), "file".to_string()),
                ("W".to_string(), "file".to_string()),
                ("V".to_string(), "cli".to_string()),
            ]
        );
    }

    #[test]
    fn repeated_singular_key_last_line_wins() {
        let overrides = parse("STACK=1K\nSTACK=2K\n").unwrap();
        assert_eq!(overrides.stack_size, Some(2048));
    }

    #[test]
    fn missing_equals_is_an_error() {
        let err = parse("STACK 1K\n").unwrap_err();
        assert!(err.contains("line 1"), "unexpected message: {err}");
    }

    #[test]
    fn uae_debug_is_not_a_config_key() {
        // CLI-only (issue #140): a stale config file must not be able to
        // start diverting guest stores.
        for key in ["UAE_DEBUG", "UAE-DEBUG"] {
            let err = parse(&format!("{key}=true\n")).unwrap_err();
            assert!(err.contains("unknown key"), "unexpected message: {err}");
        }
    }

    #[test]
    fn emu68_debug_is_not_a_config_key() {
        for key in ["EMU68_DEBUG", "EMU68-DEBUG"] {
            let err = parse(&format!("{key}=true\n")).unwrap_err();
            assert!(err.contains("unknown key"), "unexpected message: {err}");
        }
    }

    #[test]
    fn unknown_key_is_an_error() {
        let err = parse("NOPE=1\n").unwrap_err();
        assert!(err.contains("unknown key"), "unexpected message: {err}");
        assert!(err.contains("NOPE"), "unexpected message: {err}");
    }

    #[test]
    fn malformed_volume_is_an_error() {
        let err = parse("VOLUME=notanassign\n").unwrap_err();
        assert!(err.contains("line 1"), "unexpected message: {err}");
    }

    #[test]
    fn malformed_stack_size_is_an_error() {
        let err = parse("STACK=notanumber\n").unwrap_err();
        assert!(err.contains("line 1"), "unexpected message: {err}");
    }

    #[test]
    fn malformed_cpu_is_an_error() {
        let err = parse("CPU=68999\n").unwrap_err();
        assert!(err.contains("line 1"), "unexpected message: {err}");
    }

    #[test]
    fn malformed_bool_is_an_error() {
        let err = parse("FPU=yes\n").unwrap_err();
        assert!(err.contains("line 1"), "unexpected message: {err}");
    }

    #[test]
    fn term_keys_parse() {
        let overrides = parse("TERM_ESCAPES=off\nTERM_CHARSET = On\n").unwrap();
        assert_eq!(overrides.term_escapes, Some(TermSetting::Off));
        assert_eq!(overrides.term_charset, Some(TermSetting::On));
        let err = parse("TERM_CHARSET=yes\n").unwrap_err();
        assert!(err.contains("auto, on or off"), "{err}");
    }

    #[test]
    fn term_keys_merge_higher_wins() {
        let lower = parse("TERM_ESCAPES=off\nTERM_CHARSET=off\n").unwrap();
        let higher = parse("TERM_ESCAPES=on\n").unwrap();
        let merged = merge(higher, lower);
        assert_eq!(merged.term_escapes, Some(TermSetting::On));
        assert_eq!(merged.term_charset, Some(TermSetting::Off));
    }

    #[test]
    fn jit_key_parses() {
        let overrides = parse("JIT=true\n").unwrap();
        assert_eq!(overrides.jit, Some(true));
    }

    #[test]
    fn error_reports_correct_line_number_past_comments() {
        let err = parse("# comment\nVOLUME=bad\n").unwrap_err();
        assert!(err.contains("line 2"), "unexpected message: {err}");
    }

    #[test]
    fn merge_prefers_higher_for_singular_fields() {
        let higher = Overrides {
            stack_size: Some(1),
            ..Overrides::default()
        };
        let lower = Overrides {
            stack_size: Some(2),
            ram_size: Some(3),
            ..Overrides::default()
        };
        let merged = merge(higher, lower);
        assert_eq!(merged.stack_size, Some(1));
        assert_eq!(merged.ram_size, Some(3));
    }

    #[test]
    fn merge_concatenates_repeatable_fields_higher_first() {
        let higher = Overrides {
            volumes: vec![("SYS".to_string(), PathBuf::from("/higher/sys"))],
            ..Overrides::default()
        };
        let lower = Overrides {
            volumes: vec![
                ("SYS".to_string(), PathBuf::from("/lower/sys")),
                ("WORK".to_string(), PathBuf::from("/lower/work")),
            ],
            ..Overrides::default()
        };
        let merged = merge(higher, lower);
        // higher's SYS: entry comes first, so it's the one a
        // first-match-wins lookup finds; lower's distinct WORK: entry
        // still comes through unchanged.
        assert_eq!(
            merged.volumes,
            vec![
                ("SYS".to_string(), PathBuf::from("/higher/sys")),
                ("SYS".to_string(), PathBuf::from("/lower/sys")),
                ("WORK".to_string(), PathBuf::from("/lower/work")),
            ]
        );
    }

    #[test]
    fn load_missing_file_is_ok_none() {
        let path = std::env::temp_dir().join("volamos-config-test-definitely-missing-file");
        assert_eq!(load(&path).unwrap(), None);
    }

    /// A unique temp directory, cleaned up on drop (same pattern as
    /// volamos-core's own tests).
    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            use std::sync::atomic::{AtomicU64, Ordering};
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let path = std::env::temp_dir().join(format!("volamos-config-test-{tag}-{pid}-{n}"));
            std::fs::create_dir_all(&path).expect("create temp dir");
            TempDir { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    // --- program_dir_path (issue #16) ---

    #[test]
    fn program_dir_path_uses_the_containing_directory() {
        assert_eq!(
            program_dir_path("/opt/sasc/c/sc"),
            Some(PathBuf::from("/opt/sasc/c/.volamos"))
        );
        assert_eq!(
            program_dir_path("tools/sc"),
            Some(PathBuf::from("tools/.volamos"))
        );
    }

    #[test]
    fn program_dir_path_is_none_for_a_bare_program_name() {
        // A bare name's directory is the process cwd, which the cwd
        // .volamos source already covers at higher precedence.
        assert_eq!(program_dir_path("sc"), None);
    }

    // --- relative host paths anchor to the config file's directory ---

    #[test]
    fn load_anchors_relative_volume_and_auto_assign_to_the_file_dir() {
        let tmp = TempDir::new("anchor");
        let path = tmp.path().join(".volamos");
        std::fs::write(
            &path,
            "VOLUME=LIB:lib\nVOLUME=SC:/abs/sc\nAUTO_ASSIGN=volumes\n",
        )
        .unwrap();
        let overrides = load(&path).unwrap().expect("file exists");
        assert_eq!(
            overrides.volumes,
            vec![
                ("LIB".to_string(), tmp.path().join("lib")),
                ("SC".to_string(), PathBuf::from("/abs/sc")),
            ],
            "relative host paths anchor to the file's own directory; absolute ones pass through"
        );
        assert_eq!(overrides.auto_assign_root, Some(tmp.path().join("volumes")));
    }

    // --- load_candidates: three-layer precedence + dedup ---

    #[test]
    fn program_dir_layer_sits_between_cwd_and_global() {
        let cwd_dir = TempDir::new("layer-cwd");
        let prog_dir = TempDir::new("layer-prog");
        let home_dir = TempDir::new("layer-home");
        std::fs::write(cwd_dir.path().join(".volamos"), "STACK=1K\n").unwrap();
        std::fs::write(
            prog_dir.path().join(".volamos"),
            "STACK=2K\nRAM=2M\nVOLUME=SC:/prog/sc\n",
        )
        .unwrap();
        std::fs::write(
            home_dir.path().join(".volamos"),
            "STACK=4K\nRAM=4M\nCPU=68020\nVOLUME=SC:/home/sc\n",
        )
        .unwrap();

        let merged = load_candidates([
            Some(cwd_dir.path().join(".volamos")),
            Some(prog_dir.path().join(".volamos")),
            Some(home_dir.path().join(".volamos")),
        ])
        .unwrap();

        assert_eq!(merged.stack_size, Some(1024), "cwd wins over both");
        assert_eq!(
            merged.ram_size,
            Some(2 * 1024 * 1024),
            "program dir wins over global"
        );
        assert_eq!(
            merged.cpu_type,
            Some(volamos_core::backend::CpuType::M68020),
            "global still fills what nothing higher set"
        );
        assert_eq!(
            merged.volumes.first(),
            Some(&("SC".to_string(), PathBuf::from("/prog/sc"))),
            "for a NAME: in both layers, the program dir's mapping is found first"
        );
    }

    #[test]
    fn same_file_named_by_two_sources_is_loaded_once() {
        // cwd == program dir (launching a binary out of the current
        // directory): the shared .volamos must not contribute its
        // VOLUME entries twice.
        let dir = TempDir::new("dedup");
        let path = dir.path().join(".volamos");
        std::fs::write(&path, "VOLUME=SYS:/host/sys\n").unwrap();
        let merged = load_candidates([Some(path.clone()), Some(path), None]).unwrap();
        assert_eq!(
            merged.volumes,
            vec![("SYS".to_string(), PathBuf::from("/host/sys"))]
        );
    }

    #[test]
    fn missing_candidate_files_are_fine() {
        let dir = TempDir::new("all-missing");
        let merged = load_candidates([
            Some(dir.path().join(".volamos")),
            None,
            Some(dir.path().join("also-missing/.volamos")),
        ])
        .unwrap();
        assert_eq!(merged, Overrides::default());
    }

    // --- ConfigSource: --config / --no-config (issue #457) ---

    #[test]
    fn an_explicit_config_file_is_read_alone_and_anchored_to_its_directory() {
        let dir = TempDir::new("explicit");
        let path = dir.path().join("ci.conf");
        std::fs::write(&path, "STACK=8K\nVOLUME=SRC:src\n").unwrap();
        let overrides =
            load_from(&ConfigSource::File(path), "/nowhere/near/prog").expect("file exists");
        assert_eq!(overrides.stack_size, Some(8 * 1024));
        assert_eq!(
            overrides.volumes,
            vec![("SRC".to_string(), dir.path().join("src"))]
        );
    }

    #[test]
    fn a_missing_explicit_config_file_is_an_error() {
        let dir = TempDir::new("explicit-missing");
        let path = dir.path().join("absent.conf");
        let err = load_from(&ConfigSource::File(path.clone()), "prog").unwrap_err();
        assert_eq!(err, format!("config file {} doesn't exist", path.display()));
    }

    #[test]
    fn no_config_reads_nothing_even_beside_a_program_dir_file() {
        let dir = TempDir::new("no-config");
        std::fs::write(dir.path().join(".volamos"), "STACK=8K\n").unwrap();
        let program = dir.path().join("prog");
        let overrides = load_from(&ConfigSource::None, program.to_str().unwrap()).unwrap();
        assert_eq!(overrides, Overrides::default());
    }

    // --- built_in_defaults (issue #43) ---

    #[test]
    fn built_in_defaults_installs_sys_and_its_standard_assigns() {
        let tmp = TempDir::new("defaults-sys");
        let overrides = built_in_defaults(Some(tmp.path().to_path_buf()));

        let sys_root = tmp.path().join("sys");
        assert_eq!(
            overrides.volumes.iter().find(|(n, _)| n == "SYS"),
            Some(&("SYS".to_string(), sys_root.clone()))
        );
        for (name, target) in [
            ("C", "SYS:C"),
            ("S", "SYS:S"),
            ("LIBS", "SYS:Libs"),
            ("DEVS", "SYS:Devs"),
            ("ENVARC", "SYS:Prefs/Env-Archive"),
        ] {
            assert_eq!(
                overrides.assigns.iter().find(|(n, _)| n == name),
                Some(&(name.to_string(), vec![target.to_string()])),
                "missing/wrong target for {name}:"
            );
        }
        assert_eq!(
            overrides.cwd, None,
            "the defaults layer must leave the cwd to default_cwd (issue #363)"
        );

        let sys_lazy = overrides
            .lazy_volumes
            .iter()
            .find(|lv| lv.root == sys_root)
            .expect("SYS: should be registered as a lazy volume");
        for companion in [
            sys_root.join("C"),
            sys_root.join("S"),
            sys_root.join("Libs"),
            sys_root.join("Devs"),
            sys_root.join("Prefs").join("Env-Archive"),
        ] {
            assert!(
                sys_lazy.companions.contains(&companion),
                "missing companion: {companion:?}"
            );
        }
        assert!(
            !sys_root.exists(),
            "built_in_defaults must not touch the host itself -- only naming paths, not creating them"
        );
    }

    #[test]
    fn built_in_defaults_always_installs_ram_t_and_env() {
        let tmp = TempDir::new("defaults-ram");
        // Some(...) here only to keep the SYS:-side assertions
        // deterministic in this test file; RAM:/T:/ENV: don't depend on
        // it at all (see the next test).
        let overrides = built_in_defaults(Some(tmp.path().to_path_buf()));

        let ram_entry = overrides
            .volumes
            .iter()
            .find(|(n, _)| n == "RAM")
            .expect("RAM: should be installed");
        let ram_root = ram_entry.1.clone();
        assert_eq!(
            overrides.assigns.iter().find(|(n, _)| n == "T"),
            Some(&("T".to_string(), vec!["RAM:T".to_string()]))
        );
        assert_eq!(
            overrides.assigns.iter().find(|(n, _)| n == "ENV"),
            Some(&("ENV".to_string(), vec!["RAM:env".to_string()]))
        );

        let ram_lazy = overrides
            .lazy_volumes
            .iter()
            .find(|lv| lv.root == ram_root)
            .expect("RAM: should be registered as a lazy volume");
        assert!(ram_lazy.companions.contains(&ram_root.join("T")));
        assert!(ram_lazy.companions.contains(&ram_root.join("env")));

        assert_eq!(
            overrides.ephemeral_dirs,
            vec![ram_root],
            "RAM:'s root -- and only RAM:'s root -- is ephemeral; SYS: persists across runs"
        );
    }

    #[test]
    fn built_in_defaults_without_a_volumes_dir_still_installs_ram() {
        // No explicit override; falls back to default_volumes_dir()
        // (which may or may not resolve, depending on the test
        // machine's $HOME) -- but RAM:/T:/ENV: only ever need the OS
        // temp directory, so they must appear regardless.
        let overrides = built_in_defaults(None);
        assert!(overrides.volumes.iter().any(|(n, _)| n == "RAM"));
        assert!(overrides.assigns.iter().any(|(n, _)| n == "T"));
        assert!(overrides.assigns.iter().any(|(n, _)| n == "ENV"));
        assert_eq!(overrides.ephemeral_dirs.len(), 1);
    }

    #[test]
    fn built_in_defaults_gives_ram_a_fresh_directory_each_call() {
        // Two calls (standing in for two concurrent volamos instances)
        // must never propose the same RAM: root -- see issue #43's
        // follow-up comment on why a shared/fixed RAM: would be unsafe.
        let a = built_in_defaults(None);
        let b = built_in_defaults(None);
        assert_ne!(a.ephemeral_dirs[0], b.ephemeral_dirs[0]);
    }

    #[test]
    fn built_in_defaults_do_not_override_the_first_user_volume_as_cwd_363() {
        // `-V W:<dir> prog` must start in `W:`, which `default_cwd` picks
        // as the first volume -- but only if the defaults layer leaves
        // `cwd` unset and the user's volume stays ahead of `SYS:`.
        let user = Overrides {
            volumes: vec![("W".to_string(), PathBuf::from("/host/w"))],
            ..Overrides::default()
        };
        let merged = merge(user, built_in_defaults(Some(PathBuf::from("/host/vols"))));
        assert_eq!(merged.cwd, None);
        assert_eq!(merged.volumes.first().map(|(n, _)| n.as_str()), Some("W"));
    }
}
