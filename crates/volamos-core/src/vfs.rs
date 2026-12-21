//! Volume/assign manager and Amiga path translation.
//!
//! This module is pure host-side: it never touches [`crate::cpu::Cpu`] or
//! [`crate::memory::AddressSpace`]. It only deals in Amiga path strings
//! (`"SYS:work/foo"`), host [`PathBuf`]s, and real filesystem lookups via
//! `std::fs::read_dir`. That split is deliberate — it makes path
//! resolution fully unit-testable against real temp directories without
//! any CPU/memory scaffolding, and keeps dos.library handlers (T10/T11)
//! thin wrappers around [`Vfs::resolve`].
//!
//! # Amiga path syntax
//!
//! An Amiga path is `[Vol:]component[/component...]`, where:
//!
//! - A path containing `:` splits into a volume/assign name (before the
//!   `:`) and the rest of the path (after it). A colon with nothing
//!   before it (`":work"`) means "root of the current volume": the
//!   current directory's volume/assign name is reused.
//! - A path with no `:` at all is relative to the current directory.
//! - The rest of the path is split on `/`. A *non-empty* component
//!   descends into that subdirectory. An *empty* component — produced by
//!   a leading `/`, a doubled `//`, or (for a relative path) any `/` that
//!   appears before the first non-empty component — pops one level, i.e.
//!   it means "parent directory". This is the AmigaOS convention: `/`
//!   plays the role Unix gives to `..`, so `Vol:a/b//c` means `Vol:a/c`
//!   (from `a/b`, `//` pops back up to `a`, then descends into `c`), and
//!   `Vol:a//` / `Vol:a/..` (Amiga doesn't have `..`) means the parent of
//!   `Vol:a`. A step that climbs *above* the volume root fails like a
//!   missing object -- the root has no parent (verified on a real FFS
//!   partition in amitools PR #7's writeup; see [`apply_parent_pops`]).
//!
//! # Volumes, assigns, and auto-assign
//!
//! A path's leading name (before the first `:`) is looked up, in order:
//!
//! 1. **Assigns** — a name mapped (case-insensitively) to an ordered list
//!    of *target* Amiga paths (multi-assign). Each target is itself
//!    resolved recursively (a target may start with another assign or a
//!    volume name), bounded by [`MAX_ASSIGN_DEPTH`] to catch cycles.
//! 2. **Volumes** — a name mapped (case-insensitively) to a host
//!    directory; this is the base case of the recursion.
//! 3. **Auto-assign** — if neither of the above knows the name and an
//!    auto-assign root is configured, the name is treated as an assign
//!    to a single target directory `<auto_root>/<name>` on the host,
//!    mirroring vamos's auto-assign fallback (any unresolved volume/
//!    assign name becomes a subdirectory of one fallback root instead of
//!    a hard error). If no auto-assign root is configured, this is
//!    [`VfsError::UnknownVolume`].
//!
//! Multi-assign search order: for [`ResolveMode::MustExist`], each target
//! is tried in list order and the first one where the remaining path
//! actually resolves wins. For [`ResolveMode::ParentMustExist`] (file
//! creation), only the *first* target is used — this matches vamos,
//! which always creates new files/dirs in the first entry of a
//! multi-assign rather than searching.
//!
//! # Case-insensitive lookup
//!
//! AmigaOS filesystems are case-insensitive; host filesystems (at least
//! the ones this project targets in CI) are typically case-sensitive.
//! Each path component is matched against a `read_dir` listing of its
//! parent, preferring (in order): an exact-case match, else a *unique*
//! case-insensitive match, else — if there are multiple case-insensitive
//! matches — the one that sorts first byte-wise (a deterministic but
//! otherwise arbitrary tie-break; documented here since vamos's own
//! tie-break in this rare situation isn't behaviourally load-bearing for
//! any known corpus binary). For [`ResolveMode::MustExist`], no match at
//! all is [`VfsError::NotFound`]. For [`ResolveMode::ParentMustExist`],
//! the final component is matched the same way *if* it exists, but if it
//! doesn't exist at all, it's appended verbatim (preserving the caller's
//! given case) rather than erroring, so `Open(..., MODE_NEWFILE)` creates
//! a file with the name the guest asked for.
//!
//! # Read-only volumes
//!
//! [`VfsConfig::read_only`] names volumes and assigns whose host
//! directories the guest must not change (issue #455). They are resolved
//! to host directories once, when the [`Vfs`] is built (an assign to all
//! of its targets), and [`Vfs::check_writable`] is what every call that
//! creates, deletes, renames, writes or changes the metadata of a host
//! object asks first; it fails with [`VfsError::ReadOnly`], which
//! dos.library reports as `ERROR_DISK_WRITE_PROTECTED` (214), as a
//! write-protected disk does.
//!
//! Protection belongs to the *host directory*, not to the name it was
//! reached by: a writable volume whose root contains a read-only one
//! cannot be used to write inside it, and nor can a symlink into it. The
//! check compares canonical host paths -- both the object's own entry
//! (its directory canonicalized, its name as written, so a link can be
//! told from its target) and, when it exists, its fully resolved target
//! -- and refuses if either lies inside a read-only directory. That errs
//! towards refusing: deleting a link that lives on a writable volume but
//! points into a read-only one is refused too.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

/// Recursion depth limit for assign expansion. Guards against assign
/// cycles (`A: -> B:foo`, `B: -> A:bar`) and pathological chains.
pub const MAX_ASSIGN_DEPTH: usize = 16;

/// Distinguishes the two path-resolution modes dos.library callers need.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolveMode {
    /// Every component, including the last, must already exist on the
    /// host. Used for `Open(MODE_OLDFILE)`, `Lock`, `Examine`, and
    /// similar "the object must be there" operations.
    MustExist,
    /// Every component *except* the last must already exist; the last
    /// component may or may not exist. Used for `Open(MODE_NEWFILE)`
    /// and other "create if missing" operations. If the last component
    /// exists, it's matched case-insensitively like any other
    /// component; if it doesn't exist, it's appended to the resolved
    /// host path exactly as given (preserving case for the new file).
    ParentMustExist,
}

/// Errors from Amiga path resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VfsError {
    /// A required path component (or the whole target, under
    /// [`ResolveMode::MustExist`]) doesn't exist on the host. Also the
    /// error for a parent step (`/`) that climbs above the volume root
    /// -- the root has no parent, so a real filesystem's lookup fails
    /// exactly like a missing object (see [`apply_parent_pops`]).
    NotFound {
        /// The full Amiga path that was being resolved.
        amiga_path: String,
    },
    /// A path component that should be a directory (i.e. everything but
    /// possibly the last component) exists on the host but isn't one.
    NotADirectory {
        /// The full Amiga path that was being resolved.
        amiga_path: String,
    },
    /// The leading name of a path isn't a known volume or assign, and no
    /// auto-assign root is configured to fall back to.
    UnknownVolume {
        /// The unrecognized volume/assign name.
        name: String,
    },
    /// Assign expansion recursed past [`MAX_ASSIGN_DEPTH`], almost
    /// certainly because of a cycle (e.g. `A:` resolving through `B:`
    /// back to `A:`).
    AssignLoop {
        /// The assign name whose expansion exceeded the depth limit.
        name: String,
    },
    /// The Amiga path syntax itself is malformed (e.g. more than one
    /// `:`).
    InvalidPath {
        /// A human-readable description of what was wrong.
        reason: String,
    },
    /// The object is inside a read-only volume or assign
    /// ([`VfsConfig::read_only`]), and the operation would change it.
    ReadOnly {
        /// The host path the operation was refused for.
        host_path: PathBuf,
    },
    /// The path is on a volume held in a disk image
    /// ([`Vfs::set_device_volumes`]), which has no host path: the
    /// `dos.library` call that asked is one that does not reach such
    /// volumes.
    DeviceVolume {
        /// The full Amiga path that was being resolved.
        amiga_path: String,
    },
    /// A host filesystem operation failed for a reason not covered
    /// above (permissions, I/O error, etc).
    Io {
        /// `Display` of the underlying `std::io::Error`.
        message: String,
    },
}

impl fmt::Display for VfsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            VfsError::NotFound { amiga_path } => {
                write!(f, "object not found: {amiga_path}")
            }
            VfsError::NotADirectory { amiga_path } => {
                write!(f, "not a directory: {amiga_path}")
            }
            VfsError::UnknownVolume { name } => {
                write!(f, "unknown volume or assign: {name}:")
            }
            VfsError::AssignLoop { name } => {
                write!(f, "assign loop detected while expanding {name}:")
            }
            VfsError::InvalidPath { reason } => {
                write!(f, "invalid path: {reason}")
            }
            VfsError::ReadOnly { host_path } => {
                write!(f, "read-only: {}", host_path.display())
            }
            VfsError::DeviceVolume { amiga_path } => {
                write!(f, "on a disk-image volume, not a host one: {amiga_path}")
            }
            VfsError::Io { message } => write!(f, "I/O error: {message}"),
        }
    }
}

impl std::error::Error for VfsError {}

impl From<std::io::Error> for VfsError {
    fn from(err: std::io::Error) -> Self {
        VfsError::Io {
            message: err.to_string(),
        }
    }
}

/// One parsed Amiga path: an optional leading volume/assign name (`None`
/// for a path with no `:`, i.e. relative to the current directory; `Some("")`
/// for a bare leading `:`, i.e. "root of the current volume"), plus a
/// sequence of components where `Component::Parent` is an empty
/// (`/`-produced) component and `Component::Named` is a real path
/// segment.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedPath {
    /// `None`: no `:` in the path, purely relative. `Some(name)`: text
    /// before the `:` (possibly empty for a bare leading `:`).
    volume: Option<String>,
    components: Vec<Component>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Component {
    /// Step up one directory level (produced by a leading or doubled `/`).
    Parent,
    /// Descend into a named subdirectory/file.
    Named(String),
}

/// Split the part of a path after the volume/assign prefix (if any) into
/// [`Component`]s. A leading `/` or an internal `//` produces a
/// [`Component::Parent`]; anything else between slashes is a
/// [`Component::Named`]. A trailing `/` contributes nothing extra (it
/// simply terminates the last component).
fn split_components(rest: &str) -> Vec<Component> {
    if rest.is_empty() {
        return Vec::new();
    }
    let mut components = Vec::new();
    for part in rest.split('/') {
        if part.is_empty() {
            components.push(Component::Parent);
        } else {
            components.push(Component::Named(part.to_string()));
        }
    }
    // A trailing '/' produces a spurious empty-string part from
    // `split('/')` (e.g. "a/" -> ["a", ""]), which would wrongly count
    // as a Parent step. Drop a single trailing empty component that
    // corresponds to a trailing slash rather than a genuine doubled
    // slash: `split` already turned "a//" into ["a", "", ""], where the
    // *last* empty is the trailing-slash artifact and the middle one is
    // real. So: if the input didn't end with '/', nothing to trim; if
    // it did, drop exactly the final Parent we just pushed.
    if rest.ends_with('/') && matches!(components.last(), Some(Component::Parent)) {
        components.pop();
    }
    components
}

fn parse_path(amiga_path: &str) -> Result<ParsedPath, VfsError> {
    let colon_count = amiga_path.matches(':').count();
    if colon_count > 1 {
        return Err(VfsError::InvalidPath {
            reason: format!("more than one ':' in path: {amiga_path}"),
        });
    }
    if let Some(idx) = amiga_path.find(':') {
        let (vol, rest) = amiga_path.split_at(idx);
        let rest = &rest[1..]; // skip the ':'
        Ok(ParsedPath {
            volume: Some(vol.to_string()),
            components: split_components(rest),
        })
    } else {
        Ok(ParsedPath {
            volume: None,
            components: split_components(amiga_path),
        })
    }
}

/// A default-installed volume (issue #43's built-in `SYS:`/`RAM:`
/// standard-name layer, `crate::config` in the `volamos` binary crate)
/// whose root host directory -- and, since a fresh empty directory has
/// none of the standard subdirectories a real AmigaOS assign expects to
/// find inside it, a set of companion subdirectories too -- is created
/// on first actual use rather than required to pre-exist. See
/// [`Vfs::maybe_create_lazy_volume`].
///
/// Matched by *exact host path*, not by volume name: a higher-
/// precedence config layer that maps the same name to a different host
/// directory (a user's own `-V SYS:~/amiga/wb31`, say) silently opts
/// this entry out of lazy creation entirely, since
/// [`Vfs::lookup_volume`]'s first-match-wins lookup never even returns
/// this root once it's shadowed -- exactly the property that lets a
/// user's own `VOLUME=SYS:~/amiga/wb31` bring its own real `C:`/
/// `Libs:`/etc. along (the whole point of routing the standard names as
/// *assigns onto* `SYS:` rather than as independent default volumes of
/// their own), instead of volamos's synthetic skeleton silently
/// reappearing underneath it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LazyVolume {
    /// The volume's own root directory.
    pub root: PathBuf,
    /// Subdirectories created alongside `root`, at the same moment
    /// `root` itself is first created -- e.g. `SYS:`'s standard
    /// `C`/`S`/`Libs`/`Devs`/`Prefs/Env-Archive` skeleton, so an assign
    /// onto one of them (`C: -> SYS:C`) doesn't fail on a freshly
    /// created, otherwise still-empty `SYS:`.
    pub companions: Vec<PathBuf>,
}

/// Configuration for a [`Vfs`]: volume map, assign map, auto-assign
/// fallback root, and current directory.
#[derive(Debug, Clone, Default)]
pub struct VfsConfig {
    /// Volume name (case-insensitive) -> host directory.
    pub volumes: Vec<(String, PathBuf)>,
    /// Assign name (case-insensitive) -> ordered list of Amiga path
    /// targets (multi-assign search order).
    pub assigns: Vec<(String, Vec<String>)>,
    /// When set, an unrecognized `name:` is treated as an assign to
    /// `<auto_root>/name` on the host, rather than an error.
    pub auto_assign_root: Option<PathBuf>,
    /// The current directory, as an Amiga path. Must resolve to a
    /// volume-rooted path (i.e. eventually bottom out in a known/
    /// auto-assignable volume) — validated when the [`Vfs`] is built
    /// and whenever [`Vfs::set_cwd`] is called.
    pub cwd: String,
    /// Default volumes (from `crate::config`'s built-in defaults layer
    /// in the `volamos` binary crate, never from an explicit `-V`/
    /// config-file `VOLUME`) whose host directories are created on
    /// first use instead of being required to pre-exist -- see
    /// [`LazyVolume`]. Always empty for a `VfsConfig` built any other
    /// way (e.g. every test in this module).
    ///
    /// A *lazily*-created default volume's root can also be
    /// *ephemeral* (removed once the run is over -- `RAM:`'s own
    /// per-process temp directory), but that bookkeeping isn't kept
    /// here: this `Vfs`/`VfsConfig` never itself does the removing (a
    /// nested `System()`/`Execute()` run builds its *own* `Vfs` from a
    /// cloned `VfsConfig` naming the very same ephemeral path -- so a
    /// nested guest's `RAM:` is the parent's `RAM:`, matching real
    /// single-machine semantics -- and an early `Drop` when that nested
    /// `Vfs` goes out of scope would delete the directory out from
    /// under the still-running parent). Cleanup is instead the
    /// top-level caller's own job, once, after every nested run has
    /// finished, tracked independently in `crate::Options::
    /// ephemeral_dirs` in the `volamos` binary crate -- see its doc.
    pub lazy_volumes: Vec<LazyVolume>,
    /// Volume and assign names (case-insensitive) whose host directories
    /// the guest may read but not change -- see the module docs'
    /// "Read-only volumes". Each must resolve when the [`Vfs`] is built.
    pub read_only: Vec<String>,
    /// Volume and assign names (case-insensitive) whose host directories
    /// keep no `.uaem` metadata sidecars, or [`ALL_NAMES`] for every one
    /// (see [`Vfs::sidecars_enabled`]). Each must resolve when the [`Vfs`] is
    /// built.
    pub no_sidecars: Vec<String>,
    /// Files the runtime provides at Amiga paths (issue #629), such as the
    /// audio mode file `DEVS:AudioModes/VOLAMOS`: see [`VirtualFiles`].
    pub virtual_files: VirtualFiles,
}

/// The [`VfsConfig::no_sidecars`] name that stands for every volume and
/// assign (not a possible volume name).
pub const ALL_NAMES: &str = "*";

/// Files the runtime itself provides, that appear at Amiga paths whether
/// or not the host has anything there (issue #629).
///
/// They live in a host directory ([`write_virtual_files`] makes one), laid
/// out as the Amiga path says: `DEVS:AudioModes/VOLAMOS` is
/// `<root>/AudioModes/VOLAMOS`. A path that does not exist on the volume
/// or assign it names, and is one of these (or a directory above one), then
/// resolves to the generated file or directory instead of failing:
/// [`Vfs::resolve_with_amiga_path`]. So a real file always wins, and a
/// directory the host has (a `DEVS:AudioModes` of its own) is not merged with
/// the generated one for lookups, and a listing of a lock on it adds the
/// generated entries ([`Vfs::virtual_children`]) the host does not already
/// have. Only the spelling given here is covered (`DEVS:...`, not
/// `SYS:Devs/...`), case-insensitively. The root is read-only to the guest.
#[derive(Debug, Clone, Default)]
pub struct VirtualFiles {
    /// The host directory the files are in, `None` for no virtual files.
    pub root: Option<PathBuf>,
    /// The Amiga path of each file, `NAME:dir/file`.
    pub paths: Vec<String>,
}

/// What [`write_virtual_files`] made: the directory, to remove at the end of
/// the run (the caller's job, as for `RAM:`: see [`VfsConfig::lazy_volumes`]),
/// and the files' Amiga paths.
#[derive(Debug, Clone)]
pub struct VirtualFilesDir {
    pub root: PathBuf,
    pub files: VirtualFiles,
}

/// Writes `files` (an Amiga path `NAME:dir/file` and its contents) into a new
/// private host directory, read-only, laid out as [`VirtualFiles`] says.
pub fn write_virtual_files(files: &[(&str, &[u8])]) -> std::io::Result<VirtualFilesDir> {
    write_virtual_files_in(&std::env::temp_dir(), files)
}

/// [`write_virtual_files`] in the host directory `parent`.
fn write_virtual_files_in(
    parent: &Path,
    files: &[(&str, &[u8])],
) -> std::io::Result<VirtualFilesDir> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let invalid = |reason: String| std::io::Error::new(std::io::ErrorKind::InvalidInput, reason);
    // Every path is checked before anything is made, so a bad one leaves no
    // directory behind.
    let mut layout: Vec<Vec<&str>> = Vec::new();
    for (amiga_path, _) in files {
        let Some((_, rest)) = amiga_path.split_once(':') else {
            return Err(invalid(format!(
                "virtual file '{amiga_path}' has no volume or assign name"
            )));
        };
        let parts: Vec<&str> = rest.split('/').filter(|part| !part.is_empty()).collect();
        if parts.is_empty() {
            return Err(invalid(format!(
                "virtual file '{amiga_path}' names no file"
            )));
        }
        if let Some(part) = parts.iter().find(|part| !is_safe_component(part)) {
            return Err(invalid(format!(
                "virtual file '{amiga_path}' has an unusable component '{part}'"
            )));
        }
        layout.push(parts);
    }
    let root = parent.join(format!(
        "volamos-virtual-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let write = || -> std::io::Result<()> {
        fs::create_dir_all(&root)?;
        for ((_, contents), parts) in files.iter().zip(&layout) {
            let host = parts
                .iter()
                .fold(root.clone(), |path, part| path.join(part));
            if let Some(parent) = host.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(&host, contents)?;
            let mut permissions = fs::metadata(&host)?.permissions();
            permissions.set_readonly(true);
            fs::set_permissions(&host, permissions)?;
        }
        Ok(())
    };
    if let Err(error) = write() {
        let _ = fs::remove_dir_all(&root);
        return Err(error);
    }
    Ok(VirtualFilesDir {
        files: VirtualFiles {
            root: Some(root.clone()),
            paths: files.iter().map(|(path, _)| (*path).to_string()).collect(),
        },
        root,
    })
}

/// The name of the volume made for the host's current directory when no
/// configured volume covers it (issue #518): fixed, so what a guest prints
/// through `NameFromLock` and error messages does not vary with the checkout
/// path.
pub const HOST_CWD_VOLUME: &str = "WORK";

impl VfsConfig {
    /// Starts the guest in the host directory `dir` (issue #518), which is what
    /// a program started from a shell expects of the relative names it is
    /// given: [`Self::cwd`] becomes where `dir` is in a configured volume
    /// (the deepest one that contains it, as `WORK:src/foo`), or, when none
    /// does, a volume [`HOST_CWD_VOLUME`] is made at `dir` and the guest starts
    /// at its root. Returns whether it did: `false` (nothing changed) when
    /// `dir` is not a directory that can be read, or when it is covered by no
    /// volume and the name `WORK` is already one of the user's volumes or
    /// assigns (or a directory under `--auto-assign`'s root): their
    /// `WORK:` is theirs, and the old default current directory stays.
    ///
    /// `internal` names volumes that are the runtime's own (`--libs-dir`,
    /// `--cpu-library`): the guest is never started in one of them.
    pub fn start_in_host_dir(&mut self, dir: &Path, internal: &[&str]) -> bool {
        let Some(canon) = std::fs::canonicalize(dir).ok().filter(|d| d.is_dir()) else {
            return false;
        };
        let mut best: Option<(&str, PathBuf, usize)> = None;
        for (name, root) in &self.volumes {
            if name == crate::dispatch::LIBS_DIR_OVERRIDE_VOLUME
                || internal.iter().any(|i| i.eq_ignore_ascii_case(name))
            {
                continue;
            }
            let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.clone());
            if let Ok(rel) = canon.strip_prefix(&root) {
                let depth = root.components().count();
                if best.as_ref().is_none_or(|(_, _, d)| depth > *d) {
                    best = Some((name, rel.to_path_buf(), depth));
                }
            }
        }
        if let Some((name, rel, _)) = best {
            // A name an Amiga path cannot say (a `:` in a directory name, or
            // bytes that are not text) leaves the old default.
            let Some(rel) = rel.to_str().filter(|r| !r.contains(':')) else {
                return false;
            };
            let rel = rel.replace(std::path::MAIN_SEPARATOR, "/");
            self.cwd = format!("{name}:{rel}");
            return true;
        }
        let taken = self
            .volumes
            .iter()
            .map(|(n, _)| n)
            .chain(self.assigns.iter().map(|(n, _)| n))
            .any(|n| n.eq_ignore_ascii_case(HOST_CWD_VOLUME))
            || self
                .auto_assign_root
                .as_ref()
                .is_some_and(|root| root.join(HOST_CWD_VOLUME).exists());
        if taken {
            return false;
        }
        self.volumes.push((HOST_CWD_VOLUME.to_string(), canon));
        self.cwd = format!("{HOST_CWD_VOLUME}:");
        true
    }

    /// Makes sure `dir` (a host directory) is reachable through some
    /// volume: if no configured volume's root contains it, adds one
    /// rooted at `dir` itself and returns its name. `None` when `dir`
    /// was already covered, or does not exist.
    ///
    /// The name is the directory's own (a volume labelled after its
    /// disk, as on a real machine), with `:` and `/` replaced and cut to
    /// 30 characters, `PROG` for a directory with no name (`/`), and
    /// made unique against every volume and assign name already present
    /// (case-insensitively) with a numeric suffix. It is appended last,
    /// so it never changes which volume is "the first" for the default
    /// current directory.
    ///
    /// This is what lets a program started from a directory no `-V`
    /// covers still have a `PROGDIR:` and a home directory, and a
    /// `--workbench` start pass locks for its own and its project files'
    /// directories.
    pub fn cover_host_dir(&mut self, dir: &Path) -> Option<String> {
        let canon = std::fs::canonicalize(dir).ok().filter(|d| d.is_dir())?;
        // The internal `--libs-dir` volume is an implementation detail the
        // guest must never be handed a path on, so it covers nothing.
        let covered = self
            .volumes
            .iter()
            .filter(|(name, _)| name != crate::dispatch::LIBS_DIR_OVERRIDE_VOLUME)
            .any(|(_, root)| {
                let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.clone());
                canon.starts_with(root)
            });
        if covered {
            return None;
        }
        let base: String = canon
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
            .chars()
            .map(|c| {
                if c == ':' || c == '/' || c.is_control() {
                    '_'
                } else {
                    c
                }
            })
            .take(30)
            .collect();
        let base = if base.is_empty() {
            "PROG".to_string()
        } else {
            base
        };
        // Names a program's directory must not take: the assign
        // `set_program_dir` installs and the DOS devices.
        const RESERVED: [&str; 7] = ["PROGDIR", "NIL", "CON", "RAW", "PIPE", "PRT", "*"];
        let auto_root = self.auto_assign_root.clone();
        let taken = |name: &str| {
            RESERVED.iter().any(|r| r.eq_ignore_ascii_case(name))
                || self
                    .volumes
                    .iter()
                    .map(|(n, _)| n)
                    .chain(self.assigns.iter().map(|(n, _)| n))
                    .any(|n| n.eq_ignore_ascii_case(name))
                // `--auto-assign` would resolve `name:` to a directory
                // under its root: do not shadow one that exists.
                || auto_root.as_ref().is_some_and(|root| root.join(name).exists())
        };
        let mut name = base.clone();
        let mut n = 2;
        while taken(&name) {
            let suffix = format!("_{n}");
            let keep: String = base.chars().take(30 - suffix.len()).collect();
            name = format!("{keep}{suffix}");
            n += 1;
        }
        self.volumes.push((name.clone(), canon));
        Some(name)
    }
}

/// Result of [`Vfs::resolve_with_amiga_path`]: a resolved host path plus
/// the normalized Amiga path that reached it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    /// The resolved host filesystem path (same as [`Vfs::resolve`]).
    pub host_path: PathBuf,
    /// The normalized Amiga path, e.g. `"SYS:work/Foo.txt"` -- see
    /// [`Vfs::resolve_with_amiga_path`]'s docs for exactly how each
    /// component's case is chosen.
    pub amiga_path: String,
}

/// The volume/assign manager. See the module docs for path semantics.
#[derive(Debug, Clone)]
pub struct Vfs {
    config: VfsConfig,
    /// The host directories [`VfsConfig::read_only`] names, as resolved
    /// when this `Vfs` was built, each with its canonical form once that
    /// can be had: a lazy default volume's directory may not exist until
    /// first use, so it is looked for again until it does (see
    /// [`Self::canonical_root`]).
    read_only_roots: Vec<(PathBuf, std::sync::OnceLock<PathBuf>)>,
    /// The host directories [`VfsConfig::no_sidecars`] names, resolved the
    /// same way; `no_sidecars_everywhere` when it holds [`ALL_NAMES`].
    no_sidecar_roots: Vec<(PathBuf, std::sync::OnceLock<PathBuf>)>,
    no_sidecars_everywhere: bool,
    /// The host roots of [`VfsConfig::volumes`], in the same order, with
    /// their canonical forms cached the same way, for
    /// [`Self::amiga_path_for_host_dir`].
    volume_roots: Vec<(PathBuf, std::sync::OnceLock<PathBuf>)>,
    /// The names of the volumes held in disk images (issue #461), which
    /// [`crate::dosdev`] serves and this must not: see
    /// [`Self::set_device_volumes`].
    device_volumes: Vec<String>,
    /// Whether the process's current directory is on one of them, so that
    /// a name with no volume part is not a host path either.
    cwd_on_device: bool,
}

impl Vfs {
    /// Build a `Vfs` from a config, validating that `cwd` resolves, and
    /// that every [`VfsConfig::read_only`] name does.
    pub fn new(config: VfsConfig) -> Result<Self, VfsError> {
        let volume_roots = config
            .volumes
            .iter()
            .map(|(_, root)| (root.clone(), std::sync::OnceLock::new()))
            .collect();
        let mut vfs = Vfs {
            config,
            read_only_roots: Vec::new(),
            no_sidecar_roots: Vec::new(),
            no_sidecars_everywhere: false,
            volume_roots,
            device_volumes: Vec::new(),
            cwd_on_device: false,
        };
        // Validate cwd resolves to *some* volume root (doesn't need to
        // exist on the host as a directory for us to accept it as
        // configuration, but the volume/assign chain must be sound).
        vfs.expand_to_volume_root(&vfs.config.cwd)?;
        let mut roots = Vec::new();
        for name in &vfs.config.read_only {
            roots.extend(vfs.assign_targets(name.trim_end_matches(':'), 0)?);
        }
        // The generated files are the runtime's, not the guest's to change.
        roots.extend(vfs.config.virtual_files.root.clone());
        vfs.read_only_roots = roots
            .into_iter()
            .map(|root| (root, std::sync::OnceLock::new()))
            .collect();
        let mut roots = Vec::new();
        for name in &vfs.config.no_sidecars {
            if name.trim_end_matches(':') == ALL_NAMES {
                vfs.no_sidecars_everywhere = true;
            } else {
                roots.extend(vfs.assign_targets(name.trim_end_matches(':'), 0)?);
            }
        }
        vfs.no_sidecar_roots = roots
            .into_iter()
            .map(|root| (root, std::sync::OnceLock::new()))
            .collect();
        Ok(vfs)
    }

    /// Whether `name` (no colon) is one of this `Vfs`'s own volumes or
    /// assigns, a lazy default volume included. No side effects.
    pub fn claims_name(&self, name: &str) -> bool {
        self.lookup_volume_path(name).is_some() || self.lookup_assign(name).is_some()
    }

    /// Tells this `Vfs` which volume names are held in disk images and
    /// whether the current directory is on one (issue #461).
    ///
    /// Those volumes have no host directory. The `dos.library` calls that
    /// reach them ask [`crate::dosdev`] before they come here, so a name on
    /// one that does arrive is from a call that does not, and resolving it
    /// would answer for the wrong place: a relative name would land in the
    /// host current directory the process left when it went onto the
    /// image. Every resolution of such a name fails with
    /// [`VfsError::DeviceVolume`] instead, which is the one guard all of
    /// those calls share.
    pub(crate) fn set_device_volumes(&mut self, names: Vec<String>, cwd_on_device: bool) {
        self.device_volumes = names;
        self.cwd_on_device = cwd_on_device;
    }

    /// Whether the guest may change the host object at `host_path`: `Err`
    /// ([`VfsError::ReadOnly`]) when it lies inside a read-only volume or
    /// assign. See the module docs' "Read-only volumes".
    pub fn check_writable(&self, host_path: &Path) -> Result<(), VfsError> {
        if self.is_read_only(host_path) {
            return Err(VfsError::ReadOnly {
                host_path: host_path.to_path_buf(),
            });
        }
        Ok(())
    }

    /// Whether `host_path` keeps `.uaem` metadata sidecars: `false` when it
    /// lies inside a volume or assign [`VfsConfig::no_sidecars`] names, or
    /// they are off everywhere. Then an existing sidecar is not read, a
    /// change of protection, comment or date is accepted and not stored, and
    /// none is created, moved or removed.
    pub fn sidecars_enabled(&self, host_path: &Path) -> bool {
        if self.no_sidecars_everywhere {
            return false;
        }
        if self.no_sidecar_roots.is_empty() {
            return true;
        }
        // Where the entry itself is, not what a link points at: the sidecar
        // is a sibling of the entry.
        let entry = canonical_entry(host_path);
        !self
            .no_sidecar_roots
            .iter()
            .any(|root| entry.starts_with(self.canonical_root(root).as_ref()))
    }

    /// Whether `host_path` lies inside a read-only volume or assign.
    pub fn is_read_only(&self, host_path: &Path) -> bool {
        if self.read_only_roots.is_empty() {
            return false;
        }
        let entry = canonical_entry(host_path);
        let target = Some(canonical_target(host_path));
        self.read_only_roots.iter().any(|root| {
            let root = self.canonical_root(root);
            entry.starts_with(root.as_ref())
                || target
                    .as_ref()
                    .is_some_and(|t| t.starts_with(root.as_ref()))
        })
    }

    /// Whether moving or renaming the host object at `host_path` would
    /// change a read-only volume: it is inside one, or it *contains* one
    /// (renaming a writable parent of a read-only directory would move
    /// that directory out from under its protection). For `Rename`'s
    /// source and a hard link's target, where only the entry itself is
    /// affected, so a link isn't followed -- unlike
    /// [`Self::check_writable`], which also protects a link's target
    /// from writes through it. `Err` is [`VfsError::ReadOnly`].
    pub fn check_movable(&self, host_path: &Path) -> Result<(), VfsError> {
        if self.read_only_roots.is_empty() {
            return Ok(());
        }
        let entry = canonical_entry(host_path);
        if self.read_only_roots.iter().any(|root| {
            let root = self.canonical_root(root);
            entry.starts_with(root.as_ref()) || root.starts_with(&entry)
        }) {
            return Err(VfsError::ReadOnly {
                host_path: host_path.to_path_buf(),
            });
        }
        Ok(())
    }

    /// Whether `host_path` is the host directory a volume is rooted at. The
    /// guest may not delete, rename or change the protection of it: on
    /// AmigaOS the root of a volume is not an object `Delete` or `Rename`
    /// can reach, and here it would remove or move the host directory the
    /// whole volume is made of.
    pub fn is_volume_root(&self, host_path: &Path) -> bool {
        let entry = canonical_entry(host_path);
        self.volume_roots
            .iter()
            .any(|root| self.canonical_root(root).as_ref() == entry)
    }

    /// The configured volume named `name` (case-insensitively), with its
    /// own spelling and host root.
    pub fn find_volume(&self, name: &str) -> Option<&(String, PathBuf)> {
        self.config
            .volumes
            .iter()
            .find(|(vol, _)| vol.eq_ignore_ascii_case(name))
    }

    /// A root's canonical host path, cached once it exists: a read-only
    /// root, or a volume's. The root as configured keeps the assign's own
    /// spelling, so on a
    /// case-sensitive host it is first matched to the directory's real
    /// name, as path resolution would (`LIBS: -> SYS:libs` finding
    /// `SYS/Libs`). Until it exists it is canonicalized as far as it
    /// does ([`canonical_entry`]), so it still compares like for like
    /// with the canonical paths it is checked against (macOS's `/var` is
    /// `/private/var`). That costs a directory listing per missing
    /// component on each check -- only for a root that doesn't exist yet,
    /// and only on a host where the exact spelling is missing.
    fn canonical_root<'a>(
        &self,
        (root, canonical): &'a (PathBuf, std::sync::OnceLock<PathBuf>),
    ) -> std::borrow::Cow<'a, Path> {
        if let Some(canon) = canonical.get() {
            return std::borrow::Cow::Borrowed(canon);
        }
        match on_disk_case(root).and_then(|p| fs::canonicalize(p).ok()) {
            Some(canon) => std::borrow::Cow::Borrowed(canonical.get_or_init(|| canon)),
            None => std::borrow::Cow::Owned(canonical_entry(root)),
        }
    }

    /// The current directory, as an Amiga path string.
    pub fn cwd(&self) -> &str {
        &self.config.cwd
    }

    /// The configured volumes (name, host root), in configuration order.
    pub fn volumes(&self) -> &[(String, PathBuf)] {
        &self.config.volumes
    }

    /// Reverse lookup: the Amiga path for `dir` (a host directory),
    /// if it's under (or exactly) one of the configured volumes' host
    /// roots -- `None` otherwise. Only volumes are considered (not
    /// assigns, which point at Amiga paths rather than host ones, and
    /// would need their own recursive resolution to compare against a
    /// host path at all); the *longest* matching root wins, so a
    /// directory under a more specific volume mapping isn't
    /// mis-attributed to a broader one that happens to also contain
    /// it. Paths are canonicalized before comparing (`dir` falling back to
    /// the as-given path if canonicalization fails, e.g. it doesn't exist;
    /// the roots cached by [`Self::canonical_root`]) so relative
    /// `-V`/program-path arguments and `..` components don't defeat the
    /// prefix match.
    ///
    /// Added for `PROGDIR:` (issue #17): the launched binary's own
    /// containing directory is a host path (`<program>` on the CLI is
    /// resolved directly against the host filesystem, not through this
    /// `Vfs`), so turning it back into an Amiga path -- needed both to
    /// give `GetProgramDir()`'s lock a real, `Vfs`-resolvable
    /// `amiga_path` (see `doslock.rs`'s `LockEntry`) and to point the
    /// `PROGDIR:` assign somewhere -- has no other route.
    pub fn amiga_path_for_host_dir(&self, dir: &Path) -> Option<String> {
        let dir = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        let mut best: Option<(&str, PathBuf, usize)> = None;
        for ((name, _), root) in self.config.volumes.iter().zip(&self.volume_roots) {
            let root_canon = self.canonical_root(root);
            if let Ok(rel) = dir.strip_prefix(root_canon.as_ref()) {
                let depth = root_canon.components().count();
                if best.as_ref().is_none_or(|(_, _, d)| depth > *d) {
                    best = Some((name, rel.to_path_buf(), depth));
                }
            }
        }
        let (name, rel, _) = best?;
        let rel_str = rel
            .to_string_lossy()
            .replace(std::path::MAIN_SEPARATOR, "/");
        if rel_str.is_empty() {
            Some(format!("{name}:"))
        } else {
            Some(format!("{name}:{rel_str}"))
        }
    }

    /// Creates or replaces the assign `name:` -> `targets` (an ordered
    /// list of Amiga paths, per [`VfsConfig::assigns`]'s own
    /// convention -- a single-element list for a regular assign,
    /// multiple for a multi-assign). Case-insensitive on `name`, like
    /// every other lookup in this module. Used by `crate::dosassign`'s
    /// `AssignLock`/`AssignPath`/`AssignAdd` handlers, which resolve
    /// their `lock`/`path` arguments down to Amiga path strings before
    /// calling this.
    pub fn set_assign(&mut self, name: &str, targets: Vec<String>) {
        match self
            .config
            .assigns
            .iter_mut()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
        {
            Some((_, existing)) => *existing = targets,
            None => self.config.assigns.push((name.to_string(), targets)),
        }
    }

    /// How many targets the assign `name:` has: `Some(1)` for a regular
    /// assign, more for a multi-assign, `None` if there is no such assign.
    pub(crate) fn assign_target_count(&self, name: &str) -> Option<usize> {
        self.lookup_assign(name).map(|targets| targets.len())
    }

    /// Every target of the assign `name:`, in search order.
    pub(crate) fn assign_target_list(&self, name: &str) -> Option<Vec<String>> {
        self.lookup_assign(name)
    }

    /// The first target of the assign `name:`, if there is one (the
    /// single target of a regular assign).
    pub(crate) fn assign_target(&self, name: &str) -> Option<String> {
        self.config
            .assigns
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .and_then(|(_, targets)| targets.first().cloned())
    }

    /// Removes the assign `name:` if one exists (a no-op otherwise).
    /// Used by `crate::dosassign`'s `AssignLock(name, 0)` ("cancel"
    /// form).
    pub fn remove_assign(&mut self, name: &str) {
        self.config
            .assigns
            .retain(|(n, _)| !n.eq_ignore_ascii_case(name));
    }

    /// Set the current directory. The new value is validated (assign/
    /// volume chain must resolve) before being accepted; on error the
    /// old cwd is left in place.
    pub fn set_cwd(&mut self, amiga_path: &str) -> Result<(), VfsError> {
        // Resolve relative to the *current* cwd first, so callers can
        // pass relative paths (e.g. CurrentDir with a Lock-relative
        // path), then normalize back to an absolute Amiga-path string
        // for storage.
        let normalized = self.normalize_to_absolute(amiga_path)?;
        self.expand_to_volume_root(&normalized)?;
        self.config.cwd = normalized;
        Ok(())
    }

    /// Makes `amiga_path` the current directory without re-validating it:
    /// for restoring a process's own, already-validated directory when
    /// the scheduler switches to it (see `crate::dosproc`).
    pub(crate) fn restore_cwd(&mut self, amiga_path: &str) {
        self.config.cwd = amiga_path.to_string();
    }

    /// Resolve an Amiga path to a host path.
    pub fn resolve(&self, amiga_path: &str, mode: ResolveMode) -> Result<PathBuf, VfsError> {
        Ok(self.resolve_with_amiga_path(amiga_path, mode)?.host_path)
    }

    /// As [`Vfs::resolve`], but also reconstructs the *normalized* Amiga
    /// path that got you there: `leading_name:` (the assign/volume name
    /// actually used -- not necessarily what a relative/bare-`:` input
    /// started with) followed by each component's on-disk-matched case
    /// (or, for a not-yet-existing final `ParentMustExist` component,
    /// the caller's own case, same as [`Vfs::resolve`] itself).
    ///
    /// Added for T11: a `Lock` needs to remember *which* Amiga path it
    /// was resolved from (not just the host path) so `CurrentDir` can
    /// later hand that string to [`Vfs::set_cwd`] -- a host [`PathBuf`]
    /// alone can't be turned back into an Amiga path (multiple Amiga
    /// paths, or none, may map to the same host directory once
    /// assigns/auto-assign are involved).
    pub fn resolve_with_amiga_path(
        &self,
        amiga_path: &str,
        mode: ResolveMode,
    ) -> Result<Resolved, VfsError> {
        match self.resolve_on_host(amiga_path, mode) {
            // What the host does not have, the runtime may provide: see
            // [`VirtualFiles`].
            Err(not_found @ VfsError::NotFound { .. })
                if mode == ResolveMode::MustExist && self.config.virtual_files.root.is_some() =>
            {
                self.virtual_lookup(amiga_path).ok_or(not_found)
            }
            other => other,
        }
    }

    /// [`Self::resolve_with_amiga_path`] for a path that is on the host.
    fn resolve_on_host(&self, amiga_path: &str, mode: ResolveMode) -> Result<Resolved, VfsError> {
        let parsed = parse_path(amiga_path)?;
        let on_device = match parsed.volume.as_deref() {
            None | Some("") => self.cwd_on_device,
            Some(name) => self
                .device_volumes
                .iter()
                .any(|d| d.eq_ignore_ascii_case(name)),
        };
        if on_device {
            return Err(VfsError::DeviceVolume {
                amiga_path: amiga_path.to_string(),
            });
        }

        // Real AmigaDOS: `CurrentDir()` accepts a lock on a plain file,
        // not just a directory (the AmigaDOS Manual's own worked
        // example: `CurrentDir(lock); Open("", MODE_OLDFILE)` "depends
        // on the empty string describing the object locked by the
        // current directory of the calling process, even if this
        // locked object turns out to be a file" -- a feature every
        // AmigaDOS filesystem supports). Real `C:` commands (e.g.
        // `Type`) go further and pass the matched object's own bare
        // name rather than `""`, which still works for the same reason:
        // a plain file has nothing to search "inside" it, so a real
        // filesystem's relative-lookup packet just returns the
        // locked/current-dir object itself regardless of what relative
        // name was asked for. `amiga_path` here has no volume prefix at
        // all (`parsed.volume.is_none()` -- a bare `:` is excluded,
        // since that always means "root of the current volume",
        // unaffected by the cwd's own directory-ness) -- if the cwd
        // itself doesn't currently resolve to a directory, short-circuit
        // straight to it rather than trying to append `amiga_path`'s
        // own components onto a non-directory base, which can only ever
        // fail. `MustExist` only: `ParentMustExist` (creating a new file
        // "inside" a file-cwd) isn't a real scenario this needs to
        // support yet.
        if parsed.volume.is_none() && mode == ResolveMode::MustExist {
            let cwd_resolved =
                self.resolve_with_amiga_path(&self.config.cwd, ResolveMode::MustExist)?;
            if !cwd_resolved.host_path.is_dir() {
                return Ok(cwd_resolved);
            }
        }

        let vol_name = self.leading_name(&parsed, amiga_path)?;
        let components = self.effective_components(&parsed)?;
        self.resolve_chain(&vol_name, &components, amiga_path, mode, 0)
    }

    /// The tail of [`Self::resolve_with_amiga_path`]: resolves `components`
    /// under the volume or assign `vol_name`.
    ///
    /// A path that steps up (`/`) past the root of an *assign* does not
    /// fail the way it does at a volume root: an assign `C: -> SYS:C` has
    /// `SYS:` above it, so `C:/` is `SYS:` and `Lock("/")` from a cwd of
    /// `C:` works. When the pops underflow, the path is therefore re-rooted
    /// at each of the assign's targets (their own components then absorb
    /// the extra pops) and resolved again, recursing through nested
    /// assigns; only popping past a real volume root is `NotFound`
    /// (issue #362).
    fn resolve_chain(
        &self,
        vol_name: &str,
        components: &[Component],
        amiga_path: &str,
        mode: ResolveMode,
        depth: usize,
    ) -> Result<Resolved, VfsError> {
        let named = match apply_parent_pops(components, amiga_path) {
            Ok(named) => named,
            Err(not_found @ VfsError::NotFound { .. })
                if self.is_assign_name(vol_name) && depth <= MAX_ASSIGN_DEPTH =>
            {
                let targets = self.lookup_assign(vol_name).unwrap_or_default();
                let mut last_err = not_found;
                for target in &targets {
                    let target_parsed = parse_path(target)?;
                    let target_vol = self.leading_name(&target_parsed, target)?;
                    let mut combined = target_parsed.components;
                    combined.extend(components.iter().cloned());
                    match self.resolve_chain(&target_vol, &combined, amiga_path, mode, depth + 1) {
                        Ok(resolved) => return Ok(resolved),
                        Err(e) => last_err = e,
                    }
                }
                return Err(last_err);
            }
            Err(e) => return Err(e),
        };
        let targets = self.assign_targets(vol_name, 0)?;

        let (host_path, matched) = match mode {
            ResolveMode::MustExist => {
                let mut last_err = None;
                let mut found = None;
                for base in &targets {
                    match resolve_named_components(base, &named, true, amiga_path) {
                        Ok(result) => {
                            found = Some(result);
                            break;
                        }
                        Err(e) => last_err = Some(e),
                    }
                }
                found.ok_or_else(|| {
                    last_err.unwrap_or(VfsError::NotFound {
                        amiga_path: amiga_path.to_string(),
                    })
                })?
            }
            ResolveMode::ParentMustExist => {
                let base = targets.first().ok_or_else(|| VfsError::InvalidPath {
                    reason: format!("no resolution targets for '{amiga_path}'"),
                })?;
                resolve_named_components(base, &named, false, amiga_path)?
            }
        };

        Ok(Resolved {
            host_path,
            amiga_path: format!("{vol_name}:{}", matched.join("/")),
        })
    }

    /// The generated file or directory at `amiga_path`, if it is one of the
    /// [`VirtualFiles`] or a directory above one (never the volume root).
    fn virtual_lookup(&self, amiga_path: &str) -> Option<Resolved> {
        let root = self.config.virtual_files.root.as_ref()?;
        let parsed = parse_path(amiga_path).ok()?;
        let vol_name = self.leading_name(&parsed, amiga_path).ok()?;
        let components = self.effective_components(&parsed).ok()?;
        let named = apply_parent_pops(&components, amiga_path).ok()?;
        if named.is_empty() {
            return None;
        }
        for virtual_path in &self.config.virtual_files.paths {
            let Some((volume, rest)) = virtual_path.split_once(':') else {
                continue;
            };
            if !volume.eq_ignore_ascii_case(&vol_name) {
                continue;
            }
            let own: Vec<&str> = rest.split('/').filter(|part| !part.is_empty()).collect();
            if named.len() > own.len()
                || !named
                    .iter()
                    .zip(&own)
                    .all(|(asked, own)| asked.eq_ignore_ascii_case(own))
            {
                continue;
            }
            let matched = &own[..named.len()];
            let host_path = matched
                .iter()
                .fold(root.clone(), |path, part| path.join(part));
            return Some(Resolved {
                host_path,
                amiga_path: format!("{vol_name}:{}", matched.join("/")),
            });
        }
        None
    }

    /// The entries the runtime provides inside the directory `amiga_path`
    /// names ([`VirtualFiles`]): name and host path, sorted by name. Empty for
    /// a directory that holds none. A directory listing adds these to what
    /// the host has, so a `DEVS:AudioModes` of the user's own shows the
    /// generated `VOLAMOS` as well; [`Self::resolve_with_amiga_path`] already
    /// finds them by path.
    pub fn virtual_children(&self, amiga_path: &str) -> Vec<(String, PathBuf)> {
        let Some(dir) = self.virtual_lookup(amiga_path) else {
            return Vec::new();
        };
        let Ok(entries) = fs::read_dir(&dir.host_path) else {
            return Vec::new();
        };
        let mut children: Vec<(String, PathBuf)> = entries
            .filter_map(Result::ok)
            .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
            .collect();
        children.sort();
        children
    }

    /// Whether `name` is an assign (and not a volume): something with a
    /// directory above it that `/` can reach.
    pub fn is_assign_name(&self, name: &str) -> bool {
        self.lookup_volume(name).is_none() && self.lookup_assign(name).is_some()
    }

    /// Determine the leading volume/assign name for a parsed path,
    /// falling back to the cwd's volume for a bare leading `:` or a
    /// fully relative path share the same starting point: the cwd's
    /// leading name. The returned name uses the *configured* spelling
    /// (via [`Self::canonical_name_spelling`]), not the caller's, so a
    /// lock's reconstructed `amiga_path` -- what `NameFromLock` reports
    /// -- carries the canonical name the way real dos.library does
    /// (`Lock("sys:foo")` names itself `SYS:foo`), matching the
    /// on-disk-case treatment its path components already get.
    fn leading_name(&self, parsed: &ParsedPath, amiga_path: &str) -> Result<String, VfsError> {
        match &parsed.volume {
            Some(name) if !name.is_empty() => Ok(self.canonical_name_spelling(name)),
            _ => {
                // Either "no ':' at all" (relative) or "bare ':'"
                // (root of current volume): both start from the cwd's
                // leading name.
                let cwd_parsed = parse_path(&self.config.cwd)?;
                match cwd_parsed.volume {
                    Some(name) if !name.is_empty() => Ok(self.canonical_name_spelling(&name)),
                    _ => Err(VfsError::InvalidPath {
                        reason: format!(
                            "cannot resolve '{amiga_path}': current directory '{}' has no volume",
                            self.config.cwd
                        ),
                    }),
                }
            }
        }
    }

    /// Given a parsed path's leading name and its components, work out
    /// the *full* effective component list including anything
    /// contributed by the cwd (for relative paths) or by "root of
    /// current volume" (for bare leading `:`, which contributes no
    /// extra components — it explicitly means the root).
    fn effective_components(&self, parsed: &ParsedPath) -> Result<Vec<Component>, VfsError> {
        match &parsed.volume {
            Some(_) => Ok(parsed.components.clone()),
            None => {
                // Relative path: prefix with the cwd's own components
                // (not the cwd's volume name, just its path
                // components), then apply this path's components
                // (including any Parent pops) on top.
                let cwd_parsed = parse_path(&self.config.cwd)?;
                let mut combined = cwd_parsed.components;
                combined.extend(parsed.components.clone());
                Ok(combined)
            }
        }
    }

    /// Normalize an Amiga path (which may be relative, or a bare `:`)
    /// into an absolute `Vol:a/b/c` string, applying `Parent` pops.
    fn normalize_to_absolute(&self, amiga_path: &str) -> Result<String, VfsError> {
        let parsed = parse_path(amiga_path)?;
        let vol_name = self.leading_name(&parsed, amiga_path)?;
        let components = self.effective_components(&parsed)?;
        let named = apply_parent_pops(&components, amiga_path)?;
        Ok(format!("{vol_name}:{}", named.join("/")))
    }

    /// Expand an assign/volume name to its list of Amiga-path targets
    /// is not what this does; this resolves a *volume* root (i.e. the
    /// base case: `name` must eventually be an actual volume, not an
    /// assign) — used only for cwd validation, where we just need to
    /// know the chain terminates soundly.
    fn expand_to_volume_root(&self, amiga_path: &str) -> Result<PathBuf, VfsError> {
        let parsed = parse_path(amiga_path)?;
        let vol_name = self.leading_name(&parsed, amiga_path)?;
        self.host_dir_for_name(&vol_name, 0)
    }

    /// Resolve a volume/assign name down to a single host directory by
    /// following assign chains to their *first* target only (used for
    /// cwd validation; a real resolve uses [`Self::assign_targets`] to
    /// get the full multi-assign target list instead).
    fn host_dir_for_name(&self, name: &str, depth: usize) -> Result<PathBuf, VfsError> {
        if depth > MAX_ASSIGN_DEPTH {
            return Err(VfsError::AssignLoop {
                name: name.to_string(),
            });
        }
        if let Some(dir) = self.lookup_volume_path(name) {
            return Ok(dir);
        }
        if let Some(targets) = self.lookup_assign(name) {
            let first = targets.first().ok_or_else(|| VfsError::InvalidPath {
                reason: format!("assign '{name}:' has no targets"),
            })?;
            let target_parsed = parse_path(first)?;
            let target_vol = self.leading_name(&target_parsed, first)?;
            let base = self.host_dir_for_name(&target_vol, depth + 1)?;
            let named = apply_parent_pops(&target_parsed.components, first)?;
            return Ok(join_components(&base, &named));
        }
        if let Some(root) = &self.config.auto_assign_root {
            return auto_assign_dir(root, name);
        }
        Err(VfsError::UnknownVolume {
            name: name.to_string(),
        })
    }

    /// The configured spelling of a volume/assign name (volumes first,
    /// then assigns, matching the lookup order used for resolution),
    /// or `name` unchanged if it matches neither -- an auto-assign name
    /// keeps the caller's spelling, since its host directory is named
    /// by exactly that spelling and there's no configured form to
    /// prefer.
    fn canonical_name_spelling(&self, name: &str) -> String {
        if let Some((configured, _)) = self
            .config
            .volumes
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
        {
            return configured.clone();
        }
        if let Some((configured, _)) = self
            .config
            .assigns
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
        {
            return configured.clone();
        }
        name.to_string()
    }

    /// Pure lookup: `name`'s configured host directory, if any -- no
    /// side effects. Used for validation-only lookups (cwd soundness
    /// checking via [`Self::host_dir_for_name`]) that must never touch
    /// the host filesystem just because a cwd happens to name a lazy
    /// default volume -- see [`Self::lookup_volume`], the side-
    /// effecting version real path resolution uses instead.
    fn lookup_volume_path(&self, name: &str) -> Option<PathBuf> {
        self.config
            .volumes
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, dir)| dir.clone())
    }

    /// As [`Self::lookup_volume_path`], but also lazily creates the
    /// directory if `name` resolves to one of [`VfsConfig::lazy_volumes`]'s
    /// own roots (see [`Self::maybe_create_lazy_volume`]). This is what
    /// every *real* path resolution (`assign_targets`, and so
    /// everything built on it) uses -- constructing a `Vfs` or merely
    /// `cd`ing into a lazy volume must not touch the host, only an
    /// actual file operation against it should.
    fn lookup_volume(&self, name: &str) -> Option<PathBuf> {
        let dir = self.lookup_volume_path(name)?;
        self.maybe_create_lazy_volume(&dir);
        Some(dir)
    }

    /// If `dir` is exactly one of [`VfsConfig::lazy_volumes`]'s own
    /// roots and doesn't exist on the host yet, creates it -- and its
    /// companion subdirectories -- now. Best-effort: a creation failure
    /// here isn't reported (there's no `IoErr()`-shaped error channel
    /// at this layer, and [`Self::lookup_volume`] must still return the
    /// path either way), it just means the caller's *own* subsequent
    /// real filesystem operation (the `read_dir`/`metadata` this lookup
    /// was for) fails with its own, perfectly ordinary `IoErr()`
    /// instead -- exactly as if the directory had gone missing for any
    /// other reason.
    fn maybe_create_lazy_volume(&self, dir: &Path) {
        let Some(lazy) = self.config.lazy_volumes.iter().find(|lv| lv.root == dir) else {
            return;
        };
        if lazy.root.exists() {
            return;
        }
        if fs::create_dir_all(&lazy.root).is_err() {
            return;
        }
        for companion in &lazy.companions {
            let _ = fs::create_dir_all(companion);
        }
    }

    fn lookup_assign(&self, name: &str) -> Option<Vec<String>> {
        self.config
            .assigns
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, targets)| targets.clone())
    }

    /// Expand `name:` into the full ordered list of host directories a
    /// multi-assign search should try (for a plain volume, this is a
    /// single-element list). Each assign target is itself resolved
    /// recursively (it may reference another assign or a volume),
    /// bounded by [`MAX_ASSIGN_DEPTH`].
    fn assign_targets(&self, name: &str, depth: usize) -> Result<Vec<PathBuf>, VfsError> {
        if depth > MAX_ASSIGN_DEPTH {
            return Err(VfsError::AssignLoop {
                name: name.to_string(),
            });
        }
        if let Some(dir) = self.lookup_volume(name) {
            return Ok(vec![dir]);
        }
        if let Some(targets) = self.lookup_assign(name) {
            if targets.is_empty() {
                return Err(VfsError::InvalidPath {
                    reason: format!("assign '{name}:' has no targets"),
                });
            }
            let mut result = Vec::new();
            for target in &targets {
                let target_parsed = parse_path(target)?;
                let target_vol = self.leading_name(&target_parsed, target)?;
                let bases = self.assign_targets(&target_vol, depth + 1)?;
                let named = apply_parent_pops(&target_parsed.components, target)?;
                for base in bases {
                    result.push(join_components(&base, &named));
                }
            }
            return Ok(result);
        }
        if let Some(root) = &self.config.auto_assign_root {
            return Ok(vec![auto_assign_dir(root, name)?]);
        }
        Err(VfsError::UnknownVolume {
            name: name.to_string(),
        })
    }
}

/// Apply `Parent` (pop-one-level) components against a flat list of
/// preceding `Named` components, producing the final list of named
/// segments to walk from the volume/assign root. Popping past the root
/// (more `Parent`s than preceding `Named`s) is an error: the volume
/// root has no parent, so a real filesystem's lookup rejects the path
/// (verified on a real FFS partition in amitools PR #7's writeup --
/// vamos rejects it the same way since that change; an earlier version
/// of this function clamped at the root instead, which let paths
/// resolve that error out on the real OS).
fn apply_parent_pops(
    components: &[Component],
    original_path: &str,
) -> Result<Vec<String>, VfsError> {
    let mut stack: Vec<String> = Vec::new();
    for c in components {
        match c {
            Component::Named(name) => stack.push(name.clone()),
            Component::Parent => {
                if stack.pop().is_none() {
                    return Err(VfsError::NotFound {
                        amiga_path: original_path.to_string(),
                    });
                }
            }
        }
    }
    Ok(stack)
}

/// `path` as it is spelled on disk, each component matched
/// case-insensitively against its directory's listing where the exact
/// spelling doesn't exist ([`find_case_insensitive`]); `None` if some
/// component isn't there at all.
fn on_disk_case(path: &Path) -> Option<PathBuf> {
    if path.exists() {
        return Some(path.to_path_buf());
    }
    let parent = on_disk_case(path.parent()?)?;
    let name = path.file_name()?.to_str()?;
    let found = find_case_insensitive(&parent, name).ok()??;
    Some(parent.join(found))
}

/// `path` with its directory part canonicalized (from the deepest part
/// that exists) and the rest, including its own last component, kept as
/// written: where the entry itself lives, without following it if it is
/// a link. For [`Vfs::is_read_only`].
fn canonical_entry(path: &Path) -> PathBuf {
    let (Some(mut base), Some(name)) = (path.parent(), path.file_name()) else {
        return fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    };
    let mut tail = vec![name];
    loop {
        let dir = if base.as_os_str().is_empty() {
            Path::new(".")
        } else {
            base
        };
        if let Ok(mut canon) = fs::canonicalize(dir) {
            canon.extend(tail.iter().rev());
            return canon;
        }
        match (base.parent(), base.file_name()) {
            (Some(parent), Some(name)) => {
                tail.push(name);
                base = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

/// Where writing through `path` would land: its canonical form, and for
/// a link whose target does not exist yet (a dangling soft link, which
/// `fs::canonicalize` refuses) the place the link points at, followed
/// link by link. Creating the target through such a link is a write
/// there, so [`Vfs::is_read_only`] has to judge that place, not the
/// link's own.
fn canonical_target(path: &Path) -> PathBuf {
    let mut path = path.to_path_buf();
    // A cycle of links ends at the limit, as the host's own resolution does.
    for _ in 0..40 {
        if let Ok(canon) = fs::canonicalize(&path) {
            return canon;
        }
        match fs::read_link(canonical_entry(&path)) {
            Ok(link) => {
                path = match canonical_entry(&path).parent() {
                    Some(parent) => parent.join(link),
                    None => link,
                };
            }
            Err(_) => break,
        }
    }
    canonical_entry(&path)
}

/// Whether `name` may be used as one host path component taken from a
/// guest-supplied Amiga path. Rejects the names that would let a guest
/// leave the directory it is resolving under -- `.`, `..`, anything
/// containing a path separator, and NUL -- since [`find_case_insensitive`]
/// only ever matches names `read_dir` lists (which never includes `.`/
/// `..`), but the append-verbatim branch of [`resolve_named_components`]
/// and the auto-assign root join take the guest's spelling as-is. Without
/// this, `MakeLink("SYS:esc", "SYS:..", TRUE)` created a host symlink to
/// the volume's parent, and `--auto-assign` resolved `/etc:hosts` to
/// `/etc/hosts` (issue #358).
pub(crate) fn is_safe_component(name: &str) -> bool {
    !(name.is_empty()
        || name == "."
        || name == ".."
        || name.contains(['/', ':', '\0'])
        || (cfg!(windows) && name.contains('\\')))
}

/// The host directory an auto-assign name maps to under `root`, or
/// [`VfsError::InvalidPath`] if `name` isn't a single plain component
/// (see [`is_safe_component`]).
fn auto_assign_dir(root: &Path, name: &str) -> Result<PathBuf, VfsError> {
    if !is_safe_component(name) {
        return Err(VfsError::InvalidPath {
            reason: format!("auto-assign volume name '{name}' is not a plain directory name"),
        });
    }
    Ok(root.join(name))
}

fn join_components(base: &Path, named: &[String]) -> PathBuf {
    let mut path = base.to_path_buf();
    for n in named {
        path.push(n);
    }
    path
}

/// Walk `named` components from `base` on the real host filesystem,
/// matching each one case-insensitively against `read_dir` output. If
/// `last_must_exist` is true (MustExist mode), every component
/// including the last must be found. Otherwise (ParentMustExist mode),
/// every component but the last must be found and be a directory; the
/// last component is matched case-insensitively if present, else
/// appended verbatim (preserving the caller's case) so newly created
/// files/dirs get the name the guest asked for.
///
/// Returns the resolved host path *and* the list of matched (or, for a
/// not-yet-existing final `ParentMustExist` component, verbatim) names,
/// in order -- the latter is what [`Vfs::resolve_with_amiga_path`] uses
/// to reconstruct a normalized Amiga path.
fn resolve_named_components(
    base: &Path,
    named: &[String],
    last_must_exist: bool,
    original_path: &str,
) -> Result<(PathBuf, Vec<String>), VfsError> {
    let mut current = base.to_path_buf();
    if named.is_empty() {
        return Ok((current, Vec::new()));
    }
    let mut matched = Vec::with_capacity(named.len());
    let last_index = named.len() - 1;
    for (i, name) in named.iter().enumerate() {
        let is_last = i == last_index;
        let must_exist = !is_last || last_must_exist;
        // Checked up front, not only where a name is appended verbatim:
        // the guarantee must not rest on `read_dir` never listing `..`.
        if !is_safe_component(name) {
            return Err(VfsError::InvalidPath {
                reason: format!("'{name}' is not a valid file name: {original_path}"),
            });
        }
        match find_case_insensitive(&current, name)? {
            Some(matched_name) => {
                current.push(&matched_name);
                matched.push(matched_name);
            }
            None => {
                if must_exist {
                    return Err(VfsError::NotFound {
                        amiga_path: original_path.to_string(),
                    });
                } else {
                    // Last component of a ParentMustExist resolution,
                    // doesn't exist yet: append verbatim, preserving
                    // the caller's given case.
                    current.push(name);
                    matched.push(name.clone());
                    return Ok((current, matched));
                }
            }
        }
        if !is_last {
            let meta = fs::metadata(&current)?;
            if !meta.is_dir() {
                return Err(VfsError::NotADirectory {
                    amiga_path: original_path.to_string(),
                });
            }
        }
    }
    Ok((current, matched))
}

/// Look up `name` within `dir` on the host, case-insensitively.
/// Preference order: exact-case match; else the unique case-insensitive
/// match; else, if there are multiple case-insensitive matches, the one
/// that sorts first (byte-wise) among them — a deterministic tie-break
/// (see module docs). Returns `Ok(None)` if there's no match at all
/// (including if `dir` doesn't exist or isn't a directory: that's
/// reported by the caller via a subsequent `NotADirectory`/`NotFound`,
/// not here).
pub(crate) fn find_case_insensitive(dir: &Path, name: &str) -> Result<Option<String>, VfsError> {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let mut ci_matches: Vec<String> = Vec::new();
    for entry in entries {
        let entry = entry?;
        // A name that is not text cannot be what a guest's (text) name
        // means; see `doslock::sorted_dir_entries`.
        let Some(entry_name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if entry_name == name {
            return Ok(Some(entry_name));
        }
        if entry_name.eq_ignore_ascii_case(name) {
            ci_matches.push(entry_name);
        }
    }
    if ci_matches.is_empty() {
        return Ok(None);
    }
    ci_matches.sort();
    Ok(Some(ci_matches.remove(0)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// A unique temp directory, cleaned up on drop.
    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let path = std::env::temp_dir().join(format!("volamos-vfs-test-{tag}-{pid}-{n}"));
            fs::create_dir_all(&path).expect("create temp dir");
            TempDir { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }

        fn mkdir(&self, rel: &str) -> PathBuf {
            let p = self.path.join(rel);
            fs::create_dir_all(&p).expect("mkdir");
            p
        }

        fn touch(&self, rel: &str) -> PathBuf {
            let p = self.path.join(rel);
            if let Some(parent) = p.parent() {
                fs::create_dir_all(parent).expect("mkdir parent");
            }
            fs::write(&p, b"test").expect("write file");
            p
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    /// A `Vfs` with volumes `WORK:` (the temp dir) and `SRC:` (its `src`
    /// subdirectory), an assign `LIBS: -> SRC:libs`, and `read_only`.
    fn read_only_vfs(tmp: &TempDir, read_only: &[&str]) -> Vfs {
        tmp.mkdir("src/libs");
        tmp.mkdir("other");
        Vfs::new(VfsConfig {
            volumes: vec![
                ("WORK".to_string(), tmp.path().to_path_buf()),
                ("SRC".to_string(), tmp.path().join("src")),
            ],
            assigns: vec![("LIBS".to_string(), vec!["SRC:libs".to_string()])],
            cwd: "WORK:".to_string(),
            read_only: read_only.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        })
        .expect("build vfs")
    }

    /// A `Vfs` with `SYS:` over `tmp`, `DEVS:` assigned to `SYS:Devs` (which
    /// exists), and the audio mode file as a virtual file.
    fn virtual_vfs(tmp: &TempDir, cwd: &str) -> (Vfs, VirtualFilesDir) {
        tmp.mkdir("Devs");
        let generated =
            write_virtual_files(&[("DEVS:AudioModes/VOLAMOS", b"mode".as_slice())]).unwrap();
        let vfs = Vfs::new(VfsConfig {
            volumes: vec![("SYS".to_string(), tmp.path().to_path_buf())],
            assigns: vec![("DEVS".to_string(), vec!["SYS:Devs".to_string()])],
            cwd: cwd.to_string(),
            virtual_files: generated.files.clone(),
            ..Default::default()
        })
        .expect("build vfs");
        (vfs, generated)
    }

    #[test]
    fn a_virtual_file_resolves_where_the_host_has_nothing() {
        let tmp = TempDir::new("virtual-basic");
        let (vfs, generated) = virtual_vfs(&tmp, "SYS:");
        let file = vfs
            .resolve_with_amiga_path("DEVS:AudioModes/VOLAMOS", ResolveMode::MustExist)
            .unwrap();
        assert_eq!(file.host_path, generated.root.join("AudioModes/VOLAMOS"));
        assert_eq!(fs::read(&file.host_path).unwrap(), b"mode");
        assert_eq!(file.amiga_path, "DEVS:AudioModes/VOLAMOS");
        // The directory above it is the generated one too, and the case
        // of the name does not matter (the reply uses the file's own).
        let dir = vfs
            .resolve_with_amiga_path("devs:audiomodes", ResolveMode::MustExist)
            .unwrap();
        assert_eq!(dir.host_path, generated.root.join("AudioModes"));
        assert_eq!(dir.amiga_path, "DEVS:AudioModes");
        let lowercase = vfs
            .resolve_with_amiga_path("devs:audiomodes/volamos", ResolveMode::MustExist)
            .unwrap();
        assert_eq!(lowercase.host_path, file.host_path);
        // Not something it provides: still not found.
        assert!(matches!(
            vfs.resolve("DEVS:AudioModes/PAULA", ResolveMode::MustExist),
            Err(VfsError::NotFound { .. })
        ));
        assert!(matches!(
            vfs.resolve("DEVS:Other/VOLAMOS", ResolveMode::MustExist),
            Err(VfsError::NotFound { .. })
        ));
        let _ = fs::remove_dir_all(&generated.root);
    }

    #[test]
    fn a_relative_path_and_parent_steps_reach_a_virtual_file_too() {
        let tmp = TempDir::new("virtual-relative");
        let (mut vfs, generated) = virtual_vfs(&tmp, "SYS:");
        vfs.set_cwd("DEVS:").unwrap();
        let relative = vfs
            .resolve("AudioModes/VOLAMOS", ResolveMode::MustExist)
            .unwrap();
        assert_eq!(relative, generated.root.join("AudioModes/VOLAMOS"));
        let up = vfs
            .resolve(
                "DEVS:AudioModes//AudioModes/VOLAMOS",
                ResolveMode::MustExist,
            )
            .unwrap();
        assert_eq!(up, relative);
        let _ = fs::remove_dir_all(&generated.root);
    }

    #[test]
    fn a_real_file_wins_over_a_virtual_one_and_the_root_is_never_virtual() {
        let tmp = TempDir::new("virtual-shadow");
        let (vfs, generated) = virtual_vfs(&tmp, "SYS:");
        let real = tmp.touch("Devs/AudioModes/VOLAMOS");
        assert_eq!(
            vfs.resolve("DEVS:AudioModes/VOLAMOS", ResolveMode::MustExist)
                .unwrap(),
            real
        );
        // The host's own AudioModes directory is the one reached, not merged
        // with the generated one.
        assert_eq!(
            vfs.resolve("DEVS:AudioModes", ResolveMode::MustExist)
                .unwrap(),
            tmp.path().join("Devs/AudioModes")
        );
        assert_eq!(
            vfs.resolve("DEVS:", ResolveMode::MustExist).unwrap(),
            tmp.path().join("Devs")
        );
        let _ = fs::remove_dir_all(&generated.root);
    }

    #[test]
    fn virtual_files_are_read_only_and_only_for_existing_lookups() {
        let tmp = TempDir::new("virtual-readonly");
        let (vfs, generated) = virtual_vfs(&tmp, "SYS:");
        let file = vfs
            .resolve("DEVS:AudioModes/VOLAMOS", ResolveMode::MustExist)
            .unwrap();
        assert!(vfs.is_read_only(&file));
        assert!(matches!(
            vfs.check_writable(&file),
            Err(VfsError::ReadOnly { .. })
        ));
        assert!(vfs.is_read_only(&file.parent().unwrap().join("NEW")));
        // Creating a file (the parent must exist) is not redirected: DEVS:
        // is the host's.
        assert_eq!(
            vfs.resolve("DEVS:new", ResolveMode::ParentMustExist)
                .unwrap(),
            tmp.path().join("Devs/new")
        );
        assert!(!vfs.is_read_only(&tmp.path().join("Devs/new")));
        let _ = fs::remove_dir_all(&generated.root);
    }

    #[test]
    fn a_malformed_virtual_entry_does_not_hide_the_ones_after_it() {
        let tmp = TempDir::new("virtual-malformed");
        let (mut vfs, generated) = virtual_vfs(&tmp, "SYS:");
        let mut files = generated.files.clone();
        files.paths.insert(0, "no-colon-here".to_string());
        vfs.config.virtual_files = files;
        assert!(
            vfs.resolve("DEVS:AudioModes/VOLAMOS", ResolveMode::MustExist)
                .is_ok()
        );
        let _ = fs::remove_dir_all(&generated.root);
    }

    #[test]
    fn a_refused_set_of_virtual_files_leaves_no_directory_behind() {
        let tmp = TempDir::new("virtual-refused");
        let result = write_virtual_files_in(
            tmp.path(),
            &[
                ("DEVS:ok/file", b"x".as_slice()),
                ("DEVS:bad/../file", b"x".as_slice()),
            ],
        );
        assert!(result.is_err());
        assert_eq!(
            fs::read_dir(tmp.path()).unwrap().count(),
            0,
            "left something behind"
        );
        // And one that fails while writing (a file where a directory is
        // needed) removes what it had made.
        let result = write_virtual_files_in(
            tmp.path(),
            &[("DEVS:a", b"x".as_slice()), ("DEVS:a/b", b"x".as_slice())],
        );
        assert!(result.is_err());
        assert_eq!(
            fs::read_dir(tmp.path()).unwrap().count(),
            0,
            "left something behind"
        );
    }

    #[test]
    fn write_virtual_files_refuses_paths_that_would_leave_the_directory() {
        for bad in ["noname", "DEVS:", "DEVS:../x", "DEVS:a/../../x"] {
            assert!(
                write_virtual_files(&[(bad, b"x".as_slice())]).is_err(),
                "{bad} should be refused"
            );
        }
    }

    #[test]
    fn a_read_only_volume_protects_its_directory_however_it_is_reached() {
        let tmp = TempDir::new("ro-volume");
        let vfs = read_only_vfs(&tmp, &["src"]);
        let via_src = vfs
            .resolve("SRC:new.txt", ResolveMode::ParentMustExist)
            .unwrap();
        let via_work = vfs
            .resolve("WORK:src/new.txt", ResolveMode::ParentMustExist)
            .unwrap();
        assert_eq!(
            vfs.check_writable(&via_src),
            Err(VfsError::ReadOnly {
                host_path: via_src.clone()
            })
        );
        // The writable volume that contains it can't write inside it...
        assert!(vfs.is_read_only(&via_work));
        // ...but everywhere else on it is writable, the volume's own
        // root included.
        assert!(!vfs.is_read_only(&tmp.path().join("other/x")));
        assert!(!vfs.is_read_only(tmp.path()));
        // A not-yet-existing path deeper down is still inside.
        assert!(vfs.is_read_only(&tmp.path().join("src/a/b/c")));
    }

    #[test]
    fn a_read_only_assign_protects_its_targets_only() {
        let tmp = TempDir::new("ro-assign");
        let vfs = read_only_vfs(&tmp, &["LIBS:"]);
        assert!(vfs.is_read_only(&tmp.path().join("src/libs/x.library")));
        assert!(!vfs.is_read_only(&tmp.path().join("src/x.txt")));
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_into_a_read_only_volume_is_protected() {
        let tmp = TempDir::new("ro-symlink");
        let vfs = read_only_vfs(&tmp, &["SRC"]);
        let target = tmp.touch("src/f.txt");
        let link = tmp.path().join("other/link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(vfs.is_read_only(&link));
    }

    #[cfg(unix)]
    #[test]
    fn a_dangling_link_into_a_read_only_volume_is_protected() {
        // Creating the missing target through the link is a write there.
        let tmp = TempDir::new("ro-dangling");
        let vfs = read_only_vfs(&tmp, &["SRC"]);
        let link = tmp.path().join("other/link");
        std::os::unix::fs::symlink(tmp.path().join("src/not-yet"), &link).unwrap();
        assert!(vfs.is_read_only(&link));
        assert!(vfs.check_writable(&link).is_err());

        // A chain of links, the last one dangling.
        let first = tmp.path().join("other/first");
        std::os::unix::fs::symlink(&link, &first).unwrap();
        assert!(vfs.is_read_only(&first));

        // A dangling link elsewhere is still writable, and a cycle ends.
        let free = tmp.path().join("other/free");
        std::os::unix::fs::symlink(tmp.path().join("other/nowhere"), &free).unwrap();
        assert!(!vfs.is_read_only(&free));
        let loop_a = tmp.path().join("other/loop_a");
        std::os::unix::fs::symlink(tmp.path().join("other/loop_b"), &loop_a).unwrap();
        std::os::unix::fs::symlink(&loop_a, tmp.path().join("other/loop_b")).unwrap();
        assert!(!vfs.is_read_only(&loop_a));
    }

    #[test]
    fn is_volume_root_is_true_for_a_volumes_directory_only() {
        let tmp = TempDir::new("volume-root");
        let vfs = read_only_vfs(&tmp, &[]);
        assert!(vfs.is_volume_root(tmp.path()));
        assert!(vfs.is_volume_root(&tmp.path().join("src")));
        assert!(!vfs.is_volume_root(&tmp.path().join("src/libs")));
        assert!(!vfs.is_volume_root(&tmp.path().join("other")));
    }

    #[test]
    fn a_read_only_root_that_does_not_exist_yet_is_still_protected() {
        let tmp = TempDir::new("ro-lazy");
        let lazy = tmp.path().join("lazy");
        let vfs = Vfs::new(VfsConfig {
            volumes: vec![
                ("WORK".to_string(), tmp.path().to_path_buf()),
                ("LAZY".to_string(), lazy.clone()),
            ],
            cwd: "WORK:".to_string(),
            read_only: vec!["LAZY".to_string()],
            ..Default::default()
        })
        .expect("build vfs");
        // The temp dir may sit behind a symlink (macOS's /var).
        assert!(vfs.is_read_only(&lazy));
        assert!(vfs.is_read_only(&lazy.join("x")));
        assert!(vfs.check_movable(tmp.path()).is_err());
        assert!(!vfs.is_read_only(&tmp.path().join("other")));
    }

    #[cfg(unix)]
    #[test]
    fn a_link_into_a_read_only_volume_can_be_moved_but_not_written_through() {
        let tmp = TempDir::new("ro-move-link");
        let vfs = read_only_vfs(&tmp, &["SRC"]);
        let target = tmp.touch("src/f.txt");
        let link = tmp.path().join("other/link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(vfs.check_movable(&link).is_ok());
        assert!(vfs.check_writable(&link).is_err());
    }

    #[test]
    fn a_directory_containing_a_read_only_volume_cannot_be_moved() {
        let tmp = TempDir::new("ro-move");
        let vfs = read_only_vfs(&tmp, &["SRC"]);
        tmp.mkdir("other/sub");
        // WORK:'s root holds src: renaming WORK:src itself, or the root,
        // is refused; renaming a sibling is not.
        assert!(vfs.check_movable(&tmp.path().join("src")).is_err());
        assert!(vfs.check_movable(tmp.path()).is_err());
        assert!(vfs.check_movable(&tmp.path().join("other")).is_ok());
    }

    #[test]
    fn a_read_only_assign_spelled_in_another_case_still_protects() {
        let tmp = TempDir::new("ro-case");
        tmp.mkdir("Libs");
        let vfs = Vfs::new(VfsConfig {
            volumes: vec![("SYS".to_string(), tmp.path().to_path_buf())],
            assigns: vec![("LIBS".to_string(), vec!["SYS:libs".to_string()])],
            cwd: "SYS:".to_string(),
            read_only: vec!["LIBS".to_string()],
            ..Default::default()
        })
        .expect("build vfs");
        assert!(vfs.is_read_only(&tmp.path().join("Libs/x.library")));
        assert!(!vfs.is_read_only(&tmp.path().join("other")));
    }

    #[test]
    fn nothing_is_read_only_by_default_and_an_unknown_name_is_an_error() {
        let tmp = TempDir::new("ro-none");
        let vfs = read_only_vfs(&tmp, &[]);
        assert!(!vfs.is_read_only(&tmp.path().join("src/x")));
        let err = Vfs::new(VfsConfig {
            volumes: vec![("WORK".to_string(), tmp.path().to_path_buf())],
            cwd: "WORK:".to_string(),
            read_only: vec!["NOPE".to_string()],
            ..Default::default()
        })
        .unwrap_err();
        assert!(matches!(err, VfsError::UnknownVolume { .. }), "{err:?}");
    }

    /// Whether `dir`'s host filesystem is case-sensitive. Tests that
    /// need two on-disk entries differing only by case (to exercise
    /// the "multiple case-insensitive matches" and "exact match
    /// preferred" paths for real) can't run meaningfully on a
    /// case-insensitive host filesystem (the default on macOS/APFS,
    /// where creating "file.txt" after "File.txt" just overwrites the
    /// same directory entry) — such tests call this and skip
    /// themselves early rather than asserting on a filesystem that
    /// can't represent the scenario.
    fn is_case_sensitive_fs(dir: &Path) -> bool {
        let lower = dir.join(".vfs_case_probe_x");
        let upper = dir.join(".vfs_case_probe_X");
        let _ = fs::remove_file(&lower);
        let _ = fs::remove_file(&upper);
        fs::write(&lower, b"x").expect("write probe file");
        let sensitive = !upper.exists();
        let _ = fs::remove_file(&lower);
        let _ = fs::remove_file(&upper);
        sensitive
    }

    fn simple_vfs(root: &Path) -> Vfs {
        Vfs::new(VfsConfig {
            volumes: vec![("SYS".to_string(), root.to_path_buf())],
            assigns: vec![],
            auto_assign_root: None,
            cwd: "SYS:".to_string(),
            ..Default::default()
        })
        .expect("build vfs")
    }

    // --- component splitting ---

    #[test]
    fn split_components_basic() {
        assert_eq!(
            split_components("a/b/c"),
            vec![
                Component::Named("a".into()),
                Component::Named("b".into()),
                Component::Named("c".into()),
            ]
        );
    }

    #[test]
    fn split_components_leading_slash_is_parent() {
        assert_eq!(
            split_components("/foo"),
            vec![Component::Parent, Component::Named("foo".into())]
        );
    }

    #[test]
    fn split_components_doubled_slash_is_parent() {
        assert_eq!(
            split_components("a//b"),
            vec![
                Component::Named("a".into()),
                Component::Parent,
                Component::Named("b".into()),
            ]
        );
    }

    #[test]
    fn split_components_trailing_slash_is_not_parent() {
        assert_eq!(
            split_components("a/b/"),
            vec![Component::Named("a".into()), Component::Named("b".into())]
        );
    }

    #[test]
    fn split_components_empty() {
        assert_eq!(split_components(""), Vec::<Component>::new());
    }

    // --- volume mapping and basic resolution ---

    #[test]
    fn resolves_volume_root() {
        let tmp = TempDir::new("volroot");
        let vfs = simple_vfs(tmp.path());
        let resolved = vfs.resolve("SYS:", ResolveMode::MustExist).unwrap();
        assert_eq!(resolved, tmp.path());
    }

    #[test]
    fn resolves_simple_nested_path() {
        let tmp = TempDir::new("nested");
        tmp.mkdir("work");
        tmp.touch("work/foo.txt");
        let vfs = simple_vfs(tmp.path());
        let resolved = vfs
            .resolve("SYS:work/foo.txt", ResolveMode::MustExist)
            .unwrap();
        assert_eq!(resolved, tmp.path().join("work/foo.txt"));
    }

    #[test]
    fn relative_lookup_against_a_file_cwd_resolves_to_that_same_file() {
        // Real AmigaDOS: CurrentDir() accepts a lock on a plain file
        // (crate::doslock's current_dir doc), and a subsequent relative
        // lookup -- for *any* relative name, not just "" -- resolves
        // back to that same file (there's nothing to search "inside"
        // it). Confirmed against real Kickstart 3.1 (Type of a
        // nested-path file), see docs/plan.md's issue #10 writeup.
        let tmp = TempDir::new("filecwd");
        tmp.mkdir("C");
        tmp.touch("C/Assign");
        let mut vfs = simple_vfs(tmp.path());
        vfs.set_cwd("SYS:C/Assign").unwrap();

        let resolved = vfs.resolve("Assign", ResolveMode::MustExist).unwrap();
        assert_eq!(resolved, tmp.path().join("C/Assign"));

        // Any relative name works, not just a match on the file's own
        // name -- the filesystem-level rule doesn't inspect it at all.
        let resolved = vfs.resolve("WhateverName", ResolveMode::MustExist).unwrap();
        assert_eq!(resolved, tmp.path().join("C/Assign"));
    }

    #[test]
    fn relative_lookup_against_a_bare_colon_ignores_a_file_cwd() {
        // A bare leading ':' always means "root of the current volume",
        // regardless of the cwd's own directory-ness -- the file-cwd
        // special case must not swallow this.
        let tmp = TempDir::new("filecwdcolon");
        tmp.mkdir("C");
        tmp.touch("C/Assign");
        let mut vfs = simple_vfs(tmp.path());
        vfs.set_cwd("SYS:C/Assign").unwrap();

        let resolved = vfs.resolve(":C/Assign", ResolveMode::MustExist).unwrap();
        assert_eq!(resolved, tmp.path().join("C/Assign"));
    }

    #[test]
    fn volume_name_is_case_insensitive() {
        let tmp = TempDir::new("volci");
        tmp.touch("foo.txt");
        let vfs = simple_vfs(tmp.path());
        let resolved = vfs.resolve("sys:foo.txt", ResolveMode::MustExist).unwrap();
        assert_eq!(resolved, tmp.path().join("foo.txt"));
    }

    #[test]
    fn unknown_volume_without_auto_assign_errors() {
        let tmp = TempDir::new("unknownvol");
        let vfs = simple_vfs(tmp.path());
        let err = vfs.resolve("NOPE:foo", ResolveMode::MustExist).unwrap_err();
        assert_eq!(
            err,
            VfsError::UnknownVolume {
                name: "NOPE".to_string()
            }
        );
    }

    #[test]
    fn auto_assign_rejects_volume_names_that_leave_the_root_358() {
        let tmp = TempDir::new("autoassign-escape");
        let root = tmp.path().join("vols");
        fs::create_dir_all(root.join("ok")).unwrap();
        fs::write(root.join("ok").join("f.txt"), b"x").unwrap();
        fs::write(tmp.path().join("secret.txt"), b"s").unwrap();
        let vfs = Vfs::new(VfsConfig {
            volumes: vec![("SYS".to_string(), tmp.path().to_path_buf())],
            auto_assign_root: Some(root.clone()),
            cwd: "SYS:".to_string(),
            ..Default::default()
        })
        .unwrap();

        assert!(vfs.resolve("ok:f.txt", ResolveMode::MustExist).is_ok());
        for bad in ["..:secret.txt", ".:x", "a/b:x", "/etc:hosts"] {
            assert!(
                matches!(
                    vfs.resolve(bad, ResolveMode::MustExist),
                    Err(VfsError::InvalidPath { .. })
                ),
                "{bad} must be rejected, got {:?}",
                vfs.resolve(bad, ResolveMode::MustExist)
            );
        }
    }

    #[test]
    fn parent_must_exist_rejects_dot_dot_as_a_new_name_358() {
        let tmp = TempDir::new("dotdot-new-name");
        let vfs = simple_vfs(tmp.path());
        for bad in ["SYS:..", "SYS:."] {
            assert!(
                matches!(
                    vfs.resolve(bad, ResolveMode::ParentMustExist),
                    Err(VfsError::InvalidPath { .. })
                ),
                "{bad}"
            );
        }
    }

    #[test]
    fn missing_file_is_not_found() {
        let tmp = TempDir::new("missing");
        let vfs = simple_vfs(tmp.path());
        let err = vfs
            .resolve("SYS:nope.txt", ResolveMode::MustExist)
            .unwrap_err();
        assert_eq!(
            err,
            VfsError::NotFound {
                amiga_path: "SYS:nope.txt".to_string()
            }
        );
    }

    #[test]
    fn component_through_a_file_is_not_a_directory() {
        let tmp = TempDir::new("notadir");
        tmp.touch("plainfile");
        let vfs = simple_vfs(tmp.path());
        let err = vfs
            .resolve("SYS:plainfile/sub", ResolveMode::MustExist)
            .unwrap_err();
        assert_eq!(
            err,
            VfsError::NotADirectory {
                amiga_path: "SYS:plainfile/sub".to_string()
            }
        );
    }

    // --- relative-to-cwd resolution ---

    #[test]
    fn relative_path_resolves_against_cwd() {
        let tmp = TempDir::new("relcwd");
        tmp.mkdir("work");
        tmp.touch("work/foo.txt");
        let mut config = VfsConfig {
            volumes: vec![("SYS".to_string(), tmp.path().to_path_buf())],
            assigns: vec![],
            auto_assign_root: None,
            cwd: "SYS:".to_string(),
            ..Default::default()
        };
        config.cwd = "SYS:work".to_string();
        let vfs = Vfs::new(config).unwrap();
        let resolved = vfs.resolve("foo.txt", ResolveMode::MustExist).unwrap();
        assert_eq!(resolved, tmp.path().join("work/foo.txt"));
    }

    #[test]
    fn relative_path_descends_below_cwd() {
        let tmp = TempDir::new("reldescend");
        tmp.mkdir("work/sub");
        tmp.touch("work/sub/bar.txt");
        let vfs = Vfs::new(VfsConfig {
            volumes: vec![("SYS".to_string(), tmp.path().to_path_buf())],
            assigns: vec![],
            auto_assign_root: None,
            cwd: "SYS:work".to_string(),
            ..Default::default()
        })
        .unwrap();
        let resolved = vfs.resolve("sub/bar.txt", ResolveMode::MustExist).unwrap();
        assert_eq!(resolved, tmp.path().join("work/sub/bar.txt"));
    }

    // --- leading ':' semantics ---

    #[test]
    fn leading_colon_means_root_of_current_volume() {
        let tmp = TempDir::new("leadcolon");
        tmp.mkdir("work");
        tmp.touch("root.txt");
        let vfs = Vfs::new(VfsConfig {
            volumes: vec![("SYS".to_string(), tmp.path().to_path_buf())],
            assigns: vec![],
            auto_assign_root: None,
            cwd: "SYS:work".to_string(),
            ..Default::default()
        })
        .unwrap();
        let resolved = vfs.resolve(":root.txt", ResolveMode::MustExist).unwrap();
        assert_eq!(resolved, tmp.path().join("root.txt"));
    }

    // --- '/' parent semantics ---

    #[test]
    fn slash_pops_one_level_absolute() {
        let tmp = TempDir::new("slashpop");
        tmp.mkdir("a/b");
        tmp.mkdir("a/c");
        let vfs = simple_vfs(tmp.path());
        // SYS:a/b//c -> from a/b, // pops to a, then descend into c.
        let resolved = vfs.resolve("SYS:a/b//c", ResolveMode::MustExist).unwrap();
        assert_eq!(resolved, tmp.path().join("a/c"));
    }

    #[test]
    fn parent_step_above_volume_root_is_rejected() {
        let tmp = TempDir::new("above-root");
        tmp.mkdir("a");
        let vfs = simple_vfs(tmp.path());
        // The volume root has no parent, so a step above it fails like
        // a missing object -- real-FFS-verified in amitools PR #7 (an
        // earlier version of this runtime clamped at the root instead,
        // letting "SYS:/a" resolve to SYS:a).
        for path in ["SYS:/a", "SYS:/", "SYS://"] {
            let err = vfs.resolve(path, ResolveMode::MustExist);
            assert!(
                matches!(err, Err(VfsError::NotFound { .. })),
                "{path} climbs above the root and must fail, got {err:?}"
            );
        }
        // The boundary case: "SYS:a//" pops exactly back to the volume
        // root itself, which is fine -- only going *above* it fails.
        let resolved = vfs.resolve("SYS:a//", ResolveMode::MustExist).unwrap();
        assert_eq!(resolved, tmp.path());
    }

    #[test]
    fn parent_step_two_levels_matches_real_ffs_example() {
        // The shape verified on a real FFS partition in amitools PR #7:
        // `WB3.1:Libs/Picasso96///Devs/Networks` lists
        // `WB3.1:Devs/Networks` -- two parent steps from two levels
        // deep land back at the volume root.
        let tmp = TempDir::new("ffs-example");
        tmp.mkdir("Libs/Picasso96");
        tmp.mkdir("Devs/Networks");
        let vfs = simple_vfs(tmp.path());
        let resolved = vfs
            .resolve("SYS:Libs/Picasso96///Devs/Networks", ResolveMode::MustExist)
            .unwrap();
        assert_eq!(resolved, tmp.path().join("Devs/Networks"));
    }

    #[test]
    fn relative_path_pops_above_cwd() {
        let tmp = TempDir::new("relpop");
        tmp.mkdir("work/sub");
        tmp.touch("work/sibling.txt");
        let vfs = Vfs::new(VfsConfig {
            volumes: vec![("SYS".to_string(), tmp.path().to_path_buf())],
            assigns: vec![],
            auto_assign_root: None,
            cwd: "SYS:work/sub".to_string(),
            ..Default::default()
        })
        .unwrap();
        // "/sibling.txt" from cwd work/sub: leading '/' pops once (to
        // "work"), then descends into sibling.txt.
        let resolved = vfs.resolve("/sibling.txt", ResolveMode::MustExist).unwrap();
        assert_eq!(resolved, tmp.path().join("work/sibling.txt"));
    }

    // --- case-insensitive matching ---

    #[test]
    fn case_insensitive_unique_match() {
        let tmp = TempDir::new("ciunique");
        tmp.mkdir("Work");
        tmp.touch("Work/FooBar.TXT");
        let vfs = simple_vfs(tmp.path());
        let resolved = vfs
            .resolve("SYS:work/foobar.txt", ResolveMode::MustExist)
            .unwrap();
        assert_eq!(resolved, tmp.path().join("Work/FooBar.TXT"));
    }

    #[test]
    fn exact_case_preferred_over_other_case_variants() {
        let tmp = TempDir::new("ciexact");
        if !is_case_sensitive_fs(tmp.path()) {
            eprintln!("skipping: host filesystem is case-insensitive");
            return;
        }
        tmp.mkdir("work");
        tmp.touch("work/File.txt");
        tmp.touch("work/file.txt");
        let vfs = simple_vfs(tmp.path());
        // Exact-case request should hit the exact-case file even though
        // a case-insensitive sibling also exists.
        let resolved = vfs
            .resolve("SYS:work/File.txt", ResolveMode::MustExist)
            .unwrap();
        assert_eq!(resolved, tmp.path().join("work/File.txt"));
        let resolved2 = vfs
            .resolve("SYS:work/file.txt", ResolveMode::MustExist)
            .unwrap();
        assert_eq!(resolved2, tmp.path().join("work/file.txt"));
    }

    #[test]
    fn ambiguous_case_insensitive_match_picks_sorted_first() {
        let tmp = TempDir::new("ciambig");
        if !is_case_sensitive_fs(tmp.path()) {
            eprintln!("skipping: host filesystem is case-insensitive");
            return;
        }
        tmp.mkdir("work");
        tmp.touch("work/Foo.txt");
        tmp.touch("work/foo.TXT");
        let vfs = simple_vfs(tmp.path());
        // Neither is an exact match for "FOO.txt"; both are
        // case-insensitive matches. Deterministic tie-break: sorts
        // first byte-wise. "Foo.txt" < "foo.TXT" (uppercase 'F' < 'f').
        let resolved = vfs
            .resolve("SYS:work/FOO.txt", ResolveMode::MustExist)
            .unwrap();
        assert_eq!(resolved, tmp.path().join("work/Foo.txt"));
    }

    // --- assign expansion ---

    #[test]
    fn simple_assign_resolves_to_volume_subpath() {
        let tmp = TempDir::new("assignsimple");
        tmp.mkdir("libs");
        tmp.touch("libs/foo.library");
        let vfs = Vfs::new(VfsConfig {
            volumes: vec![("SYS".to_string(), tmp.path().to_path_buf())],
            assigns: vec![("LIBS".to_string(), vec!["SYS:libs".to_string()])],
            auto_assign_root: None,
            cwd: "SYS:".to_string(),
            ..Default::default()
        })
        .unwrap();
        let resolved = vfs
            .resolve("LIBS:foo.library", ResolveMode::MustExist)
            .unwrap();
        assert_eq!(resolved, tmp.path().join("libs/foo.library"));
    }

    #[test]
    fn multi_assign_tries_targets_in_order_for_must_exist() {
        let tmp = TempDir::new("multiassign");
        tmp.mkdir("libsA");
        tmp.mkdir("libsB");
        tmp.touch("libsB/only_in_b.library");
        let vfs = Vfs::new(VfsConfig {
            volumes: vec![("SYS".to_string(), tmp.path().to_path_buf())],
            assigns: vec![(
                "LIBS".to_string(),
                vec!["SYS:libsA".to_string(), "SYS:libsB".to_string()],
            )],
            auto_assign_root: None,
            cwd: "SYS:".to_string(),
            ..Default::default()
        })
        .unwrap();
        // Not in libsA, found in libsB: search order matters.
        let resolved = vfs
            .resolve("LIBS:only_in_b.library", ResolveMode::MustExist)
            .unwrap();
        assert_eq!(resolved, tmp.path().join("libsB/only_in_b.library"));
    }

    #[test]
    fn multi_assign_first_hit_wins() {
        let tmp = TempDir::new("multiwins");
        tmp.mkdir("libsA");
        tmp.mkdir("libsB");
        tmp.touch("libsA/dup.library");
        tmp.touch("libsB/dup.library");
        let vfs = Vfs::new(VfsConfig {
            volumes: vec![("SYS".to_string(), tmp.path().to_path_buf())],
            assigns: vec![(
                "LIBS".to_string(),
                vec!["SYS:libsA".to_string(), "SYS:libsB".to_string()],
            )],
            auto_assign_root: None,
            cwd: "SYS:".to_string(),
            ..Default::default()
        })
        .unwrap();
        let resolved = vfs
            .resolve("LIBS:dup.library", ResolveMode::MustExist)
            .unwrap();
        assert_eq!(resolved, tmp.path().join("libsA/dup.library"));
    }

    #[test]
    fn multi_assign_parent_must_exist_uses_first_target_only() {
        let tmp = TempDir::new("multinew");
        tmp.mkdir("libsA");
        tmp.mkdir("libsB");
        let vfs = Vfs::new(VfsConfig {
            volumes: vec![("SYS".to_string(), tmp.path().to_path_buf())],
            assigns: vec![(
                "LIBS".to_string(),
                vec!["SYS:libsA".to_string(), "SYS:libsB".to_string()],
            )],
            auto_assign_root: None,
            cwd: "SYS:".to_string(),
            ..Default::default()
        })
        .unwrap();
        let resolved = vfs
            .resolve("LIBS:new.library", ResolveMode::ParentMustExist)
            .unwrap();
        assert_eq!(resolved, tmp.path().join("libsA/new.library"));
    }

    #[test]
    fn assign_can_reference_another_assign_recursively() {
        let tmp = TempDir::new("assignrecurse");
        tmp.mkdir("libs/sub");
        tmp.touch("libs/sub/thing");
        let vfs = Vfs::new(VfsConfig {
            volumes: vec![("SYS".to_string(), tmp.path().to_path_buf())],
            assigns: vec![
                ("LIBS".to_string(), vec!["SYS:libs".to_string()]),
                ("SUBLIBS".to_string(), vec!["LIBS:sub".to_string()]),
            ],
            auto_assign_root: None,
            cwd: "SYS:".to_string(),
            ..Default::default()
        })
        .unwrap();
        let resolved = vfs
            .resolve("SUBLIBS:thing", ResolveMode::MustExist)
            .unwrap();
        assert_eq!(resolved, tmp.path().join("libs/sub/thing"));
    }

    #[test]
    fn assign_cycle_is_detected() {
        let tmp = TempDir::new("assigncycle");
        let vfs = Vfs::new(VfsConfig {
            volumes: vec![("SYS".to_string(), tmp.path().to_path_buf())],
            assigns: vec![
                ("A".to_string(), vec!["B:foo".to_string()]),
                ("B".to_string(), vec!["A:bar".to_string()]),
            ],
            auto_assign_root: None,
            cwd: "SYS:".to_string(),
            ..Default::default()
        })
        .unwrap();
        let err = vfs.resolve("A:x", ResolveMode::MustExist).unwrap_err();
        assert!(matches!(err, VfsError::AssignLoop { .. }));
    }

    // --- auto-assign fallback ---

    #[test]
    fn auto_assign_fallback_maps_unknown_name_under_root() {
        let tmp = TempDir::new("autoassign");
        let auto_root = tmp.mkdir("auto");
        fs::create_dir_all(auto_root.join("T")).unwrap();
        fs::write(auto_root.join("T/scratch"), b"x").unwrap();
        let vfs = Vfs::new(VfsConfig {
            volumes: vec![("SYS".to_string(), tmp.path().to_path_buf())],
            assigns: vec![],
            auto_assign_root: Some(auto_root.clone()),
            cwd: "SYS:".to_string(),
            ..Default::default()
        })
        .unwrap();
        let resolved = vfs.resolve("T:scratch", ResolveMode::MustExist).unwrap();
        assert_eq!(resolved, auto_root.join("T/scratch"));
    }

    #[test]
    fn auto_assign_does_not_shadow_known_volume() {
        let tmp = TempDir::new("autoshadow");
        tmp.touch("real.txt");
        let auto_root = tmp.mkdir("auto");
        let vfs = Vfs::new(VfsConfig {
            volumes: vec![("SYS".to_string(), tmp.path().to_path_buf())],
            assigns: vec![],
            auto_assign_root: Some(auto_root),
            cwd: "SYS:".to_string(),
            ..Default::default()
        })
        .unwrap();
        let resolved = vfs.resolve("SYS:real.txt", ResolveMode::MustExist).unwrap();
        assert_eq!(resolved, tmp.path().join("real.txt"));
    }

    // --- MODE_NEWFILE / ParentMustExist ---

    #[test]
    fn parent_must_exist_appends_new_name_verbatim_preserving_case() {
        let tmp = TempDir::new("newfilecase");
        tmp.mkdir("work");
        let vfs = simple_vfs(tmp.path());
        let resolved = vfs
            .resolve("SYS:work/NewFile.TXT", ResolveMode::ParentMustExist)
            .unwrap();
        assert_eq!(resolved, tmp.path().join("work/NewFile.TXT"));
    }

    #[test]
    fn parent_must_exist_matches_existing_last_component_case_insensitively() {
        let tmp = TempDir::new("newfileexisting");
        tmp.mkdir("work");
        tmp.touch("work/Existing.txt");
        let vfs = simple_vfs(tmp.path());
        let resolved = vfs
            .resolve("SYS:work/existing.txt", ResolveMode::ParentMustExist)
            .unwrap();
        // Should match the existing on-disk case, not the caller's case.
        assert_eq!(resolved, tmp.path().join("work/Existing.txt"));
    }

    #[test]
    fn parent_must_exist_errors_if_parent_missing() {
        let tmp = TempDir::new("newfilenoparent");
        let vfs = simple_vfs(tmp.path());
        let err = vfs
            .resolve("SYS:nosuchdir/new.txt", ResolveMode::ParentMustExist)
            .unwrap_err();
        assert_eq!(
            err,
            VfsError::NotFound {
                amiga_path: "SYS:nosuchdir/new.txt".to_string()
            }
        );
    }

    // --- cwd getter/setter ---

    #[test]
    fn set_cwd_validates_and_updates() {
        let tmp = TempDir::new("setcwd");
        let mut vfs = simple_vfs(tmp.path());
        vfs.set_cwd("SYS:work").unwrap();
        assert_eq!(vfs.cwd(), "SYS:work");
    }

    #[test]
    fn set_cwd_rejects_unknown_volume() {
        let tmp = TempDir::new("setcwdbad");
        let mut vfs = simple_vfs(tmp.path());
        let err = vfs.set_cwd("NOPE:work").unwrap_err();
        assert!(matches!(err, VfsError::UnknownVolume { .. }));
        // Old cwd preserved.
        assert_eq!(vfs.cwd(), "SYS:");
    }

    #[test]
    fn set_cwd_normalizes_relative_input() {
        let tmp = TempDir::new("setcwdrel");
        let mut vfs = simple_vfs(tmp.path());
        vfs.set_cwd("SYS:a/b").unwrap();
        // '/' pops one level (Amiga semantics), so "/c" from "SYS:a/b"
        // normalizes to "SYS:a/c".
        vfs.set_cwd("/c").unwrap();
        assert_eq!(vfs.cwd(), "SYS:a/c");
    }

    #[test]
    fn invalid_path_multiple_colons() {
        let tmp = TempDir::new("multicolon");
        let vfs = simple_vfs(tmp.path());
        let err = vfs
            .resolve("SYS:foo:bar", ResolveMode::MustExist)
            .unwrap_err();
        assert!(matches!(err, VfsError::InvalidPath { .. }));
    }

    // --- start_in_host_dir (issue #518) ---

    fn config_with(volumes: &[(&str, &Path)], assigns: &[(&str, &str)]) -> VfsConfig {
        VfsConfig {
            volumes: volumes
                .iter()
                .map(|(n, p)| (n.to_string(), p.to_path_buf()))
                .collect(),
            assigns: assigns
                .iter()
                .map(|(n, t)| (n.to_string(), vec![t.to_string()]))
                .collect(),
            cwd: "SYS:".to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn start_in_host_dir_uses_the_deepest_volume_that_covers_it() {
        let tmp = TempDir::new("hostcwd-covered");
        let project = tmp.mkdir("proj");
        let src = project.join("src");
        std::fs::create_dir_all(src.join("foo")).unwrap();
        let mut config = config_with(&[("SYS", tmp.path()), ("WORK", &project)], &[]);
        assert!(config.start_in_host_dir(&src.join("foo"), &[]));
        assert_eq!(config.cwd, "WORK:src/foo", "the deeper of the two roots");
        assert_eq!(config.volumes.len(), 2, "no volume made");
        assert!(config.start_in_host_dir(&project, &[]));
        assert_eq!(config.cwd, "WORK:", "a volume's own root");
    }

    #[test]
    fn start_in_host_dir_makes_work_for_a_directory_nothing_covers() {
        let tmp = TempDir::new("hostcwd-uncovered");
        let elsewhere = TempDir::new("hostcwd-uncovered-here");
        let mut config = config_with(&[("SYS", tmp.path())], &[]);
        assert!(config.start_in_host_dir(elsewhere.path(), &[]));
        assert_eq!(config.cwd, "WORK:");
        let work = config.volumes.last().unwrap();
        assert_eq!(work.0, HOST_CWD_VOLUME);
        assert_eq!(work.1, std::fs::canonicalize(elsewhere.path()).unwrap());
    }

    #[test]
    fn start_in_host_dir_leaves_a_users_own_work_alone() {
        let tmp = TempDir::new("hostcwd-taken");
        let elsewhere = TempDir::new("hostcwd-taken-here");
        // WORK: mapped to something else, as a volume or as an assign.
        for (volumes, assigns) in [
            (vec![("SYS", tmp.path()), ("work", tmp.path())], vec![]),
            (vec![("SYS", tmp.path())], vec![("WORK", "SYS:")]),
        ] {
            let mut config = config_with(&volumes, &assigns);
            let before = config.volumes.len();
            assert!(!config.start_in_host_dir(elsewhere.path(), &[]));
            assert_eq!(config.cwd, "SYS:", "the old default stays");
            assert_eq!(config.volumes.len(), before);
        }
        // Not a directory.
        let mut config = config_with(&[("SYS", tmp.path())], &[]);
        assert!(!config.start_in_host_dir(&tmp.path().join("nope"), &[]));
        assert_eq!(config.cwd, "SYS:");
    }

    #[test]
    fn start_in_host_dir_never_starts_in_an_internal_volume() {
        let tmp = TempDir::new("hostcwd-internal");
        let lib = tmp.mkdir("cpulib");
        let mut config = config_with(&[("SYS", tmp.path()), ("CPULIB", &lib)], &[]);
        assert!(config.start_in_host_dir(&lib, &["CPULIB"]));
        assert_eq!(config.cwd, "SYS:cpulib", "the user's volume, not CPULIB:");
    }

    #[test]
    fn start_in_host_dir_leaves_a_directory_an_amiga_path_cannot_name() {
        let tmp = TempDir::new("hostcwd-colon");
        let odd = tmp.path().join("a:b");
        std::fs::create_dir(&odd).unwrap();
        let mut config = config_with(&[("SYS", tmp.path())], &[]);
        assert!(!config.start_in_host_dir(&odd, &[]));
        assert_eq!(config.cwd, "SYS:", "the old default stays");
    }

    // --- amiga_path_for_host_dir (issue #17, PROGDIR:) ---

    #[test]
    fn amiga_path_for_host_dir_finds_the_volume_root_itself() {
        let tmp = TempDir::new("progdir-root");
        let vfs = simple_vfs(tmp.path());
        assert_eq!(
            vfs.amiga_path_for_host_dir(tmp.path()),
            Some("SYS:".to_string())
        );
    }

    #[test]
    fn amiga_path_for_host_dir_finds_a_nested_directory() {
        let tmp = TempDir::new("progdir-nested");
        let c_dir = tmp.mkdir("C");
        let vfs = simple_vfs(tmp.path());
        assert_eq!(
            vfs.amiga_path_for_host_dir(&c_dir),
            Some("SYS:C".to_string())
        );
    }

    #[test]
    fn amiga_path_for_host_dir_prefers_the_most_specific_volume() {
        let tmp = TempDir::new("progdir-specific");
        let inner = tmp.mkdir("inner");
        let vfs = Vfs::new(VfsConfig {
            volumes: vec![
                ("OUTER".to_string(), tmp.path().to_path_buf()),
                ("INNER".to_string(), inner.clone()),
            ],
            assigns: vec![],
            auto_assign_root: None,
            cwd: "OUTER:".to_string(),
            ..Default::default()
        })
        .expect("build vfs");
        assert_eq!(
            vfs.amiga_path_for_host_dir(&inner),
            Some("INNER:".to_string()),
            "the more specific (deeper) volume root should win, not OUTER:inner"
        );
    }

    #[test]
    fn amiga_path_for_host_dir_returns_none_outside_every_volume() {
        let tmp = TempDir::new("progdir-outside");
        let elsewhere = TempDir::new("progdir-elsewhere");
        let vfs = simple_vfs(tmp.path());
        assert_eq!(vfs.amiga_path_for_host_dir(elsewhere.path()), None);
    }

    // --- canonical lock names (amitools PR #7 parity) ---

    #[test]
    fn resolved_amiga_path_collapses_parent_steps() {
        // What NameFromLock reports must be the canonical path, not the
        // spelling the lock was created with: real dos.library reports
        // "WB3.1:Devs/Networks" for a lock taken via
        // "WB3.1:Libs/Picasso96///Devs/Networks" (amitools PR #7's
        // real-FFS example).
        let tmp = TempDir::new("canonical-steps");
        tmp.mkdir("Libs/Picasso96");
        tmp.mkdir("Devs/Networks");
        let vfs = simple_vfs(tmp.path());
        let resolved = vfs
            .resolve_with_amiga_path("SYS:Libs/Picasso96///Devs/Networks", ResolveMode::MustExist)
            .unwrap();
        assert_eq!(resolved.amiga_path, "SYS:Devs/Networks");
    }

    #[test]
    fn resolved_amiga_path_uses_the_configured_volume_spelling() {
        let tmp = TempDir::new("canonical-vol");
        tmp.mkdir("Work");
        let vfs = simple_vfs(tmp.path());
        let resolved = vfs
            .resolve_with_amiga_path("sys:work", ResolveMode::MustExist)
            .unwrap();
        assert_eq!(
            resolved.amiga_path, "SYS:Work",
            "both the volume name (configured spelling) and the component (on-disk case) canonicalize"
        );
    }

    #[test]
    fn resolved_amiga_path_uses_the_configured_assign_spelling() {
        let tmp = TempDir::new("canonical-assign");
        tmp.mkdir("stuff");
        let vfs = Vfs::new(VfsConfig {
            volumes: vec![("SYS".to_string(), tmp.path().to_path_buf())],
            assigns: vec![("Data".to_string(), vec!["SYS:stuff".to_string()])],
            auto_assign_root: None,
            cwd: "SYS:".to_string(),
            ..Default::default()
        })
        .expect("build vfs");
        let resolved = vfs
            .resolve_with_amiga_path("DATA:", ResolveMode::MustExist)
            .unwrap();
        assert_eq!(resolved.amiga_path, "Data:");
    }

    // --- lazy volumes (issue #43) ---

    #[test]
    fn lazy_volume_root_is_created_on_first_resolve() {
        let tmp = TempDir::new("lazy-root");
        let sys_root = tmp.path().join("sys");
        assert!(!sys_root.exists(), "must not exist before any resolve");
        let vfs = Vfs::new(VfsConfig {
            volumes: vec![("SYS".to_string(), sys_root.clone())],
            cwd: "SYS:".to_string(),
            lazy_volumes: vec![LazyVolume {
                root: sys_root.clone(),
                companions: vec![],
            }],
            ..Default::default()
        })
        .expect("build vfs -- cwd validation doesn't require the dir to exist yet");
        assert!(
            !sys_root.exists(),
            "building the Vfs alone must not touch the host -- lazy, not eager"
        );
        vfs.resolve("SYS:", ResolveMode::MustExist)
            .expect("resolving the volume root should succeed once created");
        assert!(sys_root.is_dir(), "should now exist");
    }

    #[test]
    fn lazy_volume_companions_are_created_alongside_the_root() {
        let tmp = TempDir::new("lazy-companions");
        let sys_root = tmp.path().join("sys");
        let vfs = Vfs::new(VfsConfig {
            volumes: vec![("SYS".to_string(), sys_root.clone())],
            assigns: vec![("C".to_string(), vec!["SYS:C".to_string()])],
            cwd: "SYS:".to_string(),
            lazy_volumes: vec![LazyVolume {
                root: sys_root.clone(),
                companions: vec![sys_root.join("C"), sys_root.join("Libs")],
            }],
            ..Default::default()
        })
        .expect("build vfs");
        // Resolving the C: assign is what triggers SYS:'s root (and so
        // its companions) to be created -- SYS:C didn't exist as a real
        // on-disk entry a moment ago, so an ordinary (non-lazy) resolve
        // would have failed here.
        let resolved = vfs
            .resolve("C:", ResolveMode::MustExist)
            .expect("the C companion should already be there once SYS: is touched");
        assert_eq!(resolved, sys_root.join("C"));
        assert!(
            sys_root.join("Libs").is_dir(),
            "every companion is created together, not just the one actually referenced"
        );
    }

    #[test]
    fn lazy_volume_is_not_recreated_once_it_exists() {
        let tmp = TempDir::new("lazy-idempotent");
        let sys_root = tmp.mkdir("sys");
        // Put something in it, so we can tell a second "creation" from
        // a no-op: create_dir_all on an existing dir is itself already
        // a no-op, but this also guards against a hypothetical future
        // change that clobbers the directory instead of leaving it.
        fs::write(sys_root.join("marker.txt"), b"x").unwrap();
        let vfs = Vfs::new(VfsConfig {
            volumes: vec![("SYS".to_string(), sys_root.clone())],
            cwd: "SYS:".to_string(),
            lazy_volumes: vec![LazyVolume {
                root: sys_root.clone(),
                companions: vec![],
            }],
            ..Default::default()
        })
        .expect("build vfs");
        vfs.resolve("SYS:", ResolveMode::MustExist).unwrap();
        assert!(sys_root.join("marker.txt").exists());
    }

    #[test]
    fn a_volume_overriding_the_same_name_is_never_treated_as_lazy() {
        // The core property the design relies on: if a higher-
        // precedence config layer maps SYS: to a *different* host
        // directory than the one `lazy_volumes` names, lookup_volume's
        // first-match-wins semantics mean the lazy entry is never even
        // consulted -- so the user's own (real, pre-existing) directory
        // is never auto-created into and never wrongly treated as
        // ephemeral.
        let tmp = TempDir::new("lazy-overridden");
        let real_sys = tmp.mkdir("real-sys");
        let default_sys = tmp.path().join("default-sys"); // never created
        let vfs = Vfs::new(VfsConfig {
            // Higher-precedence entry first, matching config::merge's
            // "higher ++ lower" convention.
            volumes: vec![
                ("SYS".to_string(), real_sys.clone()),
                ("SYS".to_string(), default_sys.clone()),
            ],
            cwd: "SYS:".to_string(),
            lazy_volumes: vec![LazyVolume {
                root: default_sys.clone(),
                companions: vec![],
            }],
            ..Default::default()
        })
        .expect("build vfs");
        let resolved = vfs.resolve("SYS:", ResolveMode::MustExist).unwrap();
        assert_eq!(resolved, real_sys, "the user's own mapping wins");
        assert!(
            !default_sys.exists(),
            "the shadowed default entry must never be created"
        );
    }

    #[test]
    fn stepping_up_from_an_assign_root_reaches_the_directory_above_its_target_362() {
        // C: -> SYS:C. `C:/` is SYS:, `C:/S` is SYS:S, and a cwd of `C:`
        // with `/` goes up too; only popping past the *volume* root fails.
        let tmp = TempDir::new("assign-parent");
        tmp.mkdir("C");
        tmp.mkdir("S");
        let mut vfs = Vfs::new(VfsConfig {
            volumes: vec![("SYS".to_string(), tmp.path().to_path_buf())],
            assigns: vec![("C".to_string(), vec!["SYS:C".to_string()])],
            cwd: "SYS:".to_string(),
            ..Default::default()
        })
        .unwrap();

        let up = vfs
            .resolve_with_amiga_path("C:/", ResolveMode::MustExist)
            .unwrap();
        assert_eq!(up.host_path, tmp.path());
        assert_eq!(up.amiga_path, "SYS:");
        let sibling = vfs.resolve("C://S", ResolveMode::MustExist);
        assert!(sibling.is_err(), "C://S would be above SYS:'s root");
        assert_eq!(
            vfs.resolve("C:/S", ResolveMode::MustExist).unwrap(),
            tmp.path().join("S")
        );
        assert!(matches!(
            vfs.resolve("SYS:/", ResolveMode::MustExist),
            Err(VfsError::NotFound { .. })
        ));

        vfs.set_cwd("C:").unwrap();
        assert_eq!(
            vfs.resolve("/", ResolveMode::MustExist).unwrap(),
            tmp.path()
        );
    }
}

#[cfg(test)]
mod cover_host_dir_tests {
    use super::*;

    fn temp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("volamos-cover-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn an_uncovered_directory_becomes_a_volume_named_after_it() {
        let root = temp("named");
        let work = root.join("work dir");
        std::fs::create_dir_all(&work).unwrap();
        let mut config = VfsConfig::default();
        assert_eq!(config.cover_host_dir(&work).as_deref(), Some("work dir"));
        assert_eq!(config.volumes.len(), 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_directory_inside_an_existing_volume_is_left_alone() {
        let root = temp("inside");
        let sub = root.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let mut config = VfsConfig {
            volumes: vec![("DH0".to_string(), root.clone())],
            ..VfsConfig::default()
        };
        assert_eq!(config.cover_host_dir(&sub), None);
        assert_eq!(config.cover_host_dir(&root), None);
        assert_eq!(config.volumes.len(), 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_name_is_made_unique_against_volumes_and_assigns() {
        let root = temp("unique");
        let a = root.join("sys");
        std::fs::create_dir_all(&a).unwrap();
        let mut config = VfsConfig {
            volumes: vec![("SYS".to_string(), root.join("elsewhere"))],
            assigns: vec![("SYS_2".to_string(), vec!["SYS:".to_string()])],
            ..VfsConfig::default()
        };
        assert_eq!(config.cover_host_dir(&a).as_deref(), Some("sys_3"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_libs_override_volume_does_not_count_as_covering() {
        let root = temp("libs");
        let prog = root.join("prog");
        std::fs::create_dir_all(&prog).unwrap();
        let mut config = VfsConfig {
            volumes: vec![(
                crate::dispatch::LIBS_DIR_OVERRIDE_VOLUME.to_string(),
                root.clone(),
            )],
            ..VfsConfig::default()
        };
        assert_eq!(config.cover_host_dir(&prog).as_deref(), Some("prog"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn reserved_and_auto_assigned_names_are_not_taken() {
        let root = temp("reserved");
        let progdir = root.join("progdir");
        let work = root.join("work");
        let auto = root.join("auto");
        std::fs::create_dir_all(&progdir).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(auto.join("work")).unwrap();
        let mut config = VfsConfig {
            auto_assign_root: Some(auto),
            ..VfsConfig::default()
        };
        assert_eq!(
            config.cover_host_dir(&progdir).as_deref(),
            Some("progdir_2")
        );
        assert_eq!(config.cover_host_dir(&work).as_deref(), Some("work_2"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_long_name_stays_within_30_characters_with_its_suffix() {
        let root = temp("long");
        let long = root.join("a".repeat(40));
        std::fs::create_dir_all(&long).unwrap();
        let mut config = VfsConfig {
            volumes: vec![("a".repeat(30), root.join("other"))],
            ..VfsConfig::default()
        };
        let name = config.cover_host_dir(&long).unwrap();
        assert_eq!(name.len(), 30);
        assert!(name.ends_with("_2"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_missing_directory_adds_nothing() {
        let mut config = VfsConfig::default();
        assert_eq!(
            config.cover_host_dir(Path::new("/nonexistent/volamos/dir")),
            None
        );
        assert!(config.volumes.is_empty());
    }

    #[test]
    fn the_new_volume_resolves_back_to_the_directory() {
        let root = temp("resolve");
        std::fs::write(root.join("f.txt"), b"x").unwrap();
        let mut config = VfsConfig::default();
        let name = config.cover_host_dir(&root).unwrap();
        config.cwd = format!("{name}:");
        let vfs = Vfs::new(config).unwrap();
        assert_eq!(
            vfs.amiga_path_for_host_dir(&root).as_deref(),
            Some(format!("{name}:").as_str())
        );
        assert!(
            vfs.resolve(&format!("{name}:f.txt"), ResolveMode::MustExist)
                .is_ok()
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
