//! `dos.library` `MatchFirst`/`MatchNext`/`MatchEnd`: the `AnchorPath`-
//! based directory-tree scanner built on top of `crate::dospattern`'s
//! matching engine. Every real `C:` command that resolves a wildcard
//! filename argument (`List`, `Copy`, `Delete`, `Dir`, `Type`, ...) --
//! including the *non-wildcard* case, where real `MatchFirst` just
//! `Lock()`s the object directly -- goes through these three calls.
//!
//! # Scope
//!
//! - **Single wildcard component only.** A pattern is split at its
//!   *last* `/` or `:` into a literal directory prefix and a final
//!   component; only that final component may contain wildcards
//!   (`SYS:C/#?`, `RAM:foo#?`, `#?.info` all work; `SYS:*/foo`, a
//!   wildcard in a *non-final* component, does not -- no known real
//!   `C:` command corpus target needs that). If the final component has
//!   no wildcard at all, the whole pattern is `Lock()`ed directly,
//!   matching real `MatchFirst`'s own documented behavior for that case
//!   exactly (down to reporting [`crate::dosfile::ERROR_OBJECT_NOT_FOUND`]
//!   on failure, per the autodoc).
//! - **Recursive descent (`APF_DODIR`) is fully supported**, and reapplies
//!   the *same* single-component pattern at every directory level --
//!   this is exactly what the NDK's own `ScanDirectories()` worked
//!   example does, and covers the realistic "scan a whole tree for
//!   `#?.info`" use case completely, without needing multi-component
//!   pattern support at all.
//! - **No hard/soft-link distinction**: a directory entry counts as
//!   "a directory" purely from `std::fs::Metadata::is_dir`, matching
//!   this runtime's existing `Examine`/`ExNext` simplification
//!   (`crate::doslock`). `APF_FollowHLinks` is accepted but has no
//!   effect (there's nothing it would change).
//! - **`ap_BreakBits`/`ap_FoundBreak` (`Ctrl-C` abort mid-scan) is not
//!   implemented** -- a scan never aborts early; `ap_FoundBreak` is
//!   never written.
//!
//! # `AnchorPath`/`AChain` layout
//!
//! Unlike `ReadArgs`'s opaque `RDArgs` anchor, real guest code reads
//! `AnchorPath` fields directly (`ap_Info.fib_FileName`, `ap_Flags`,
//! `ap_Current->an_Lock`, optionally `ap_Buf`) per the NDK's own worked
//! example, so this runtime lays out real, byte-accurate `struct
//! AnchorPath`/`struct AChain` (NDK `dos/dosasl.h`) in guest memory --
//! `AnchorPath` is caller-allocated (this runtime never allocates it),
//! `AChain` nodes are allocated on the guest heap, one per directory
//! level currently being scanned (`AnchorMatchState::levels`, a stack:
//! push on `APF_DODIR` descent, pop (with `APF_DIDDIR` signaled) on
//! exhaustion).
//!
//! ```text
//! struct AnchorPath {                    struct AChain {
//!     AChain *ap_Base;        +0             AChain *an_Child;    +0
//!     AChain *ap_Last;        +4             AChain *an_Parent;   +4
//!     LONG    ap_BreakBits;   +8             BPTR    an_Lock;     +8
//!     LONG    ap_FoundBreak;  +12            FileInfoBlock an_Info; +12 (260)
//!     BYTE    ap_Flags;       +16            BYTE    an_Flags;    +272
//!     BYTE    ap_Reserved;    +17            TEXT    an_String[1]; +273
//!     WORD    ap_Strlen;      +18        };                       (273+)
//!     FileInfoBlock ap_Info;  +20 (260)
//!     TEXT    ap_Buf[1];      +280
//! };                          (280+, caller-allocated tail)
//! ```
//!
//! # `MatchNext` state machine
//!
//! One call either (a) returns the next filtered-and-sorted entry at the
//! current (top-of-stack) directory level, advancing its cursor; (b)
//! first, if the *previous* return was a directory and the caller has
//! since set `APF_DODIR`, pushes a new level for it (clearing
//! `APF_DODIR`, setting `APF_DirChanged`) and then does (a) against the
//! new level -- immediately cascading to (c) if it's empty; or (c), on
//! exhausting the current level with a parent still on the stack, pops
//! it (unlocking its directory lock), reverts `ap_Last` to the parent's
//! `AChain`, sets `APF_DIDDIR`, and returns success *without* advancing
//! the parent's cursor -- exactly matching the NDK's own documented
//! "reverts back to the parent directory, continuing the scan there [on
//! the next call]" behavior, including `ap_Info` still showing the
//! just-exited directory's own info on the `APF_DIDDIR` return.
//! Exhausting the outermost level returns
//! [`crate::doslock::ERROR_NO_MORE_ENTRIES`].

use std::path::{Path, PathBuf};

use crate::cpu::{Cpu, DataRegister};
use crate::dispatch::{DOS_LIBRARY_BASE, DispatchError, HandlerContext, LibraryTable};
use crate::dosfile::{DosState, ERROR_OBJECT_IN_USE, ERROR_OBJECT_NOT_FOUND};
use crate::doslock::{ERROR_NO_MORE_ENTRIES, FIB_SIZE, SHARED_LOCK, fill_fib};
use crate::dospattern::{self, Node};
use crate::guestmem::{GuestHeap, addr_from_bptr, read_c_string};
use crate::lvos::dos::DOS_LVOS;
use crate::memory::AddressSpace;

/// A `ap_Strlen`/`ap_Buf` overflow, or an internal buffer overflow --
/// NDK `dos/dosasl.h`.
pub const ERROR_BUFFER_OVERFLOW: i32 = 303;

// --- struct AnchorPath field offsets ---
const AP_BASE_OFFSET: u32 = 0;
const AP_LAST_OFFSET: u32 = 4;
const AP_FLAGS_OFFSET: u32 = 16;
const AP_STRLEN_OFFSET: u32 = 18;
const AP_INFO_OFFSET: u32 = 20;
const AP_BUF_OFFSET: u32 = AP_INFO_OFFSET + FIB_SIZE; // 280

// --- struct AChain field offsets ---
const AN_PARENT_OFFSET: u32 = 4;
const AN_LOCK_OFFSET: u32 = 8;
const AN_INFO_OFFSET: u32 = 12;
/// `sizeof(struct AChain)` up to (not including) the variable-length
/// `an_String` tail -- this runtime doesn't populate `an_String` (it's
/// documented as internal-only), so nothing is allocated for it.
const ACHAIN_SIZE: u32 = AN_INFO_OFFSET + FIB_SIZE + 1; // an_Flags is 1 byte

const APF_ITSWILD: u8 = 2;
const APF_DODIR: u8 = 4;
const APF_DIDDIR: u8 = 8;
const APF_DIR_CHANGED: u8 = 64;

/// One directory currently being scanned -- one per level of `APF_DODIR`
/// recursion, kept as a stack in [`AnchorMatchState::levels`].
struct ScanLevel {
    /// Guest address of this level's `struct AChain` (whose `an_Lock`
    /// field already holds this directory's lock `BPTR`).
    achain_addr: u32,
    /// This directory's lock's own guest address, for
    /// `DosState::unlock` on pop/`MatchEnd`.
    dir_lock_addr: u32,
    /// The Amiga path that reached this directory, always ending in `:`
    /// or `/`, so a child entry's full path is just this plus its name.
    /// This is always fully `VFS`-qualified (used for real host
    /// resolution -- `lock_dir`/`Vfs`) and is *not* what `ap_Buf` is
    /// built from -- see [`Self::display_prefix`].
    dir_amiga_path: String,
    /// The prefix `ap_Buf`-bound paths for entries in this directory are
    /// built from (`join_amiga(display_prefix, name)`) -- confirmed
    /// against real Kickstart 3.1 hardware (Copperline, issue #46) to
    /// track the *caller's own pattern text*, not this module's
    /// internal `VFS`-qualified `dir_amiga_path`: a device-qualified
    /// pattern (`"sys:"`) reports device-qualified `ap_Buf` entries
    /// (`"sys:c"`), but a bare, cwd-relative pattern with no device or
    /// path prefix at all (`"Shell-Startup"`, after a prior `CurrentDir`)
    /// reports entries with *no* qualification whatsoever (`ap_Buf` ==
    /// `fib_FileName` == `"Shell-Startup"`), even though `dir_amiga_path`
    /// for that same scan is fully qualified internally (`"SYS:S/"`).
    /// Threaded independently of `dir_amiga_path` through every
    /// `APF_DODIR` descent so a scan that started unqualified stays
    /// unqualified at every depth.
    display_prefix: String,
    dir_host_path: PathBuf,
    /// Entries already filtered by the pattern and sorted, with a flag
    /// for whether each is itself a directory (eligible for further
    /// `APF_DODIR` descent).
    entries: Vec<(String, bool)>,
    /// Index into `entries` the next `MatchNext` call returns.
    cursor: usize,
    /// This directory's *own* name (i.e. the entry that was matched to
    /// trigger descending into it) -- restored into `ap_Info` when this
    /// level is popped (the `APF_DIDDIR` event), since by then the
    /// entries *inside* it have long since overwritten `ap_Info` with
    /// their own data. Matches the NDK's own documented `APF_DIDDIR`
    /// example (`Printf("leaving %s", ac->ap_Info.fib_FileName)`), which
    /// only makes sense if `ap_Info` shows the directory's own name at
    /// that point.
    self_name: String,
}

/// Live `MatchFirst`/`MatchNext` state for one `AnchorPath`, keyed by
/// its guest address in [`DosState::anchor_states`].
pub(crate) struct AnchorMatchState {
    /// `None` for a non-wildcard match (a single `Lock()`ed object, no
    /// `APF_DODIR` recursion supported -- see the module docs' "Scope"
    /// section); `Some` for a wildcard scan, reapplied at every
    /// recursively-entered directory level.
    pattern: Option<Node>,
    levels: Vec<ScanLevel>,
    /// The most recently returned entry's name and whether it's a
    /// directory, consulted by the *next* `MatchNext` call to decide
    /// whether an `APF_DODIR`-triggered descent applies. `None`
    /// immediately after an `APF_DIDDIR` return (entering a directory
    /// right after leaving one isn't a sensible operation to check for).
    pending_entry: Option<(String, bool)>,
    /// `true` exactly once: right after a non-wildcard `MatchFirst`
    /// whose target is a directory, consumed by the very next `MatchNext`
    /// call. Distinguishes "`pending_entry` is the matched object
    /// itself" (its full path is already `levels[0].dir_amiga_path`
    /// verbatim -- there's no separate parent to join it onto, e.g. a
    /// bare volume root like `"WORK:"`) from the normal case
    /// ("`pending_entry` is a real child found while scanning
    /// `levels.last()`, so its path is `join_amiga(dir_amiga_path,
    /// name)`"). Without this, descending from a bare non-wildcard
    /// directory match would double up the name (`"WORK:WORK"`) --
    /// found by running the real Workbench 3.1.4 `List` binary against a
    /// bare volume argument.
    direct_self: bool,
}

/// The "own name" `AnchorPath` reports (`ap_Info.fib_FileName`/
/// `an_Info.fib_FileName`) for a directory it has matched or is
/// scanning: the last component of its normalized Amiga path, or --
/// unlike [`own_display_name`], which plain `Lock`/`Examine` uses for
/// the same question -- **empty**, not the volume name, when there is
/// no path component at all (a bare volume root like `"SYS:"`, or a
/// pattern with a trailing separator and nothing after it).
///
/// Confirmed against real Kickstart 3.1 hardware via Copperline (issue
/// #58): `MatchFirst("sys:", ...)`'s two volume-root reports both have
/// a blank `fib_FileName` (`Printf`'s `"%s %s %ld %ld\n"` prints
/// `"  sys: 0 73"` -- two spaces, an empty first field, then `ap_Buf`).
/// A plain `Lock("SYS:")`/`Examine()` on the very same volume root,
/// under the very same real hardware, reports `fib_FileName` as `"SYS"`
/// (the volume name) instead -- confirming this blank-name convention
/// is specific to `AnchorPath`'s own reporting, matching the NDK
/// autodoc's own note that "patterns with trailing slashes may cause
/// MatchFirst()/MatchNext() to return ... a filename of the empty
/// string", not a general `own_display_name`/`Examine()` behavior to
/// apply everywhere.
fn anchor_display_name(amiga_path: &str) -> String {
    let (_, rest) = amiga_path.split_once(':').unwrap_or((amiga_path, ""));
    rest.rsplit('/')
        .find(|c| !c.is_empty())
        .unwrap_or("")
        .to_string()
}

/// Appends a trailing `/` unless `path` already ends in `:`/`/`,
/// matching [`ScanLevel::dir_amiga_path`]'s own invariant.
fn ensure_trailing_sep(path: &str) -> String {
    if path.ends_with(':') || path.ends_with('/') {
        path.to_string()
    } else {
        format!("{path}/")
    }
}

fn join_amiga(dir: &str, name: &str) -> String {
    if dir.is_empty() || dir.ends_with(':') || dir.ends_with('/') {
        format!("{dir}{name}")
    } else {
        format!("{dir}/{name}")
    }
}

fn set_flag_bit(mem: &mut dyn AddressSpace, ap_addr: u32, bit: u8, set: bool) {
    let flags = mem.read_u8(ap_addr + AP_FLAGS_OFFSET);
    mem.write_u8(
        ap_addr + AP_FLAGS_OFFSET,
        if set { flags | bit } else { flags & !bit },
    );
}

fn alloc_achain(heap: &mut GuestHeap, mem: &mut dyn AddressSpace) -> Result<u32, i32> {
    let addr = heap
        .alloc(&mut *mem, ACHAIN_SIZE)
        .map_err(|_| crate::dosfile::ERROR_NO_FREE_STORE)?;
    for i in 0..ACHAIN_SIZE {
        mem.write_u8(addr + i, 0);
    }
    Ok(addr)
}

/// Fills `ap_Info` (in the `AnchorPath` at `ap_addr`) and `an_Info` (in
/// the `AChain` at `achain_addr`) for a matched entry, and `ap_Buf`
/// (truncated to `ap_Strlen`, per the documented convention) with
/// `display_path` verbatim, if `ap_Strlen` is non-zero. Returns
/// [`ERROR_BUFFER_OVERFLOW`] (still having filled everything else) if
/// the path didn't fit.
///
/// `display_path` is *not* this module's own internal `VFS`-qualified
/// path -- every call site builds it from [`ScanLevel::display_prefix`]
/// (or, for a non-wildcard `MatchFirst`, the caller's own literal
/// pattern text) specifically so it reflects whatever qualification
/// level the caller's own pattern had, not this module's internal
/// canonical form. See `display_prefix`'s own doc for why (issue #46,
/// confirmed against real Kickstart 3.1 hardware via Copperline): this
/// reverses issue #14's conclusion that `ap_Buf` should always be
/// volume-relative, which was itself based on a real but incomplete
/// observation (see this issue's own comment thread for the full
/// story -- the short version is that #14's `Delete SYS:S/Shell-Startup`
/// repro happened to use a device-qualified pattern, and real `Delete`
/// doesn't double the prefix regardless of `ap_Buf`'s qualification, so
/// stripping was never actually the mechanism keeping it single).
#[allow(clippy::too_many_arguments)] // internal helper; one param per real FIB/AnchorPath field it fills
fn write_match_result(
    mem: &mut dyn AddressSpace,
    ap_addr: u32,
    achain_addr: u32,
    name: &str,
    is_dir: bool,
    size: u32,
    display_path: &str,
    host_path: &Path,
    sidecars: bool,
    device: Option<(&DosState, u32, Option<&str>)>,
) -> Result<(), i32> {
    if let Some((dos, dir_lock_addr, entry)) = device {
        // An entry of a volume held in a disk image (issue #461): the
        // filesystem fills the block, not a host file's metadata.
        dos.dev_anchor_fib(mem, dir_lock_addr, entry, ap_addr + AP_INFO_OFFSET, name)
            .expect("the lock is a device lock")?;
        for i in 0..FIB_SIZE {
            let b = mem.read_u8(ap_addr + AP_INFO_OFFSET + i);
            mem.write_u8(achain_addr + AN_INFO_OFFSET + i, b);
        }
    } else {
        fill_fib(
            mem,
            ap_addr + AP_INFO_OFFSET,
            name,
            is_dir,
            size,
            host_path,
            sidecars,
        );
        fill_fib(
            mem,
            achain_addr + AN_INFO_OFFSET,
            name,
            is_dir,
            size,
            host_path,
            sidecars,
        );
    }

    let strlen = mem.read_u16(ap_addr + AP_STRLEN_OFFSET) as usize;
    if strlen == 0 {
        return Ok(());
    }
    // A name on a disk is Latin-1, a host one UTF-8.
    let latin1;
    let bytes = if device.is_some() {
        latin1 = crate::dosdev::latin1_bytes(display_path);
        &latin1[..]
    } else {
        display_path.as_bytes()
    };
    let overflowed = bytes.len() + 1 > strlen;
    let n = bytes.len().min(strlen.saturating_sub(1));
    let buf_addr = ap_addr + AP_BUF_OFFSET;
    for (i, &b) in bytes[..n].iter().enumerate() {
        mem.write_u8(buf_addr + i as u32, b);
    }
    if !overflowed {
        mem.write_u8(buf_addr + n as u32, 0);
    }
    if overflowed {
        Err(ERROR_BUFFER_OVERFLOW)
    } else {
        Ok(())
    }
}

/// The entries of the directory `dir_lock_addr` is that `pattern` matches,
/// sorted by name.
fn list_entries(
    dos: &DosState,
    dir_lock_addr: u32,
    host_dir: &Path,
    pattern: &Node,
) -> Result<Vec<(String, bool)>, i32> {
    let Some(listed) = dos.dev_list_dir(dir_lock_addr) else {
        return list_and_filter(dos, dir_lock_addr, host_dir, pattern);
    };
    let mut out: Vec<(String, bool)> = listed?
        .into_iter()
        .filter(|e| dospattern::full_match(pattern, &crate::dosdev::latin1_bytes(&e.name), true))
        .map(|e| (e.name, e.is_dir))
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

fn list_and_filter(
    dos: &DosState,
    dir_lock_addr: u32,
    host_dir: &Path,
    pattern: &Node,
) -> Result<Vec<(String, bool)>, i32> {
    let mut out = Vec::new();
    // The host's entries, and the runtime's where the host has none.
    for (name, path) in crate::doslock::merged_dir_entries(dos, dir_lock_addr, host_dir)? {
        if dospattern::full_match(pattern, name.as_bytes(), true) {
            let is_dir = std::fs::symlink_metadata(&path)
                .map(|m| m.is_dir())
                .unwrap_or(false);
            out.push((name, is_dir));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

/// Locks `amiga_path` (a directory) and returns `(bptr, addr,
/// host_path)`. A thin wrapper around [`DosState::lock`] just to bundle
/// the address-derivation and host-path lookup every call site here
/// needs.
fn lock_dir(
    heap: &mut GuestHeap,
    mem: &mut dyn AddressSpace,
    dos: &mut DosState,
    amiga_path: &str,
) -> Result<(u32, u32, PathBuf), i32> {
    let bptr = dos
        .lock(heap, mem, amiga_path, SHARED_LOCK)
        .map_err(lock_error)?;
    let addr = addr_from_bptr(bptr);
    let host_path = dos.locks.get(&addr).expect("just locked").host_path.clone();
    Ok((bptr, addr, host_path))
}

/// What `MatchFirst` reports for `code`, the error of a failed `Lock`: that
/// the object is in use, or else that there is none.
fn lock_error(code: i32) -> i32 {
    if code == ERROR_OBJECT_IN_USE {
        code
    } else {
        ERROR_OBJECT_NOT_FOUND
    }
}

fn match_first(
    heap: &mut GuestHeap,
    mem: &mut dyn AddressSpace,
    dos: &mut DosState,
    pat_bytes: &[u8],
    ap_addr: u32,
) -> Result<(), i32> {
    let pat_str = crate::guestmem::guest_name(pat_bytes);
    let split_idx = pat_str.rfind([':', '/']);
    let (dir_part, display_dir_part, name_part) = match split_idx {
        Some(i) => {
            let literal = pat_str[..=i].to_string();
            (literal.clone(), literal, &pat_str[i + 1..])
        }
        None => {
            // The current directory: on a device volume when the process
            // went there, and the host's otherwise.
            let cwd = dos.dev_cwd_path().unwrap_or_else(|| {
                dos.vfs
                    .as_ref()
                    .map(|v| v.cwd().to_string())
                    .unwrap_or_default()
            });
            // Deliberately empty, *not* `cwd` -- a bare pattern with no
            // device or path prefix at all reports `ap_Buf` entries with
            // no qualification either, confirmed against real Kickstart
            // 3.1 hardware (issue #46): `MatchFirst("Shell-Startup", ...)`
            // after a `CurrentDir` reports `ap_Buf == fib_FileName ==
            // "Shell-Startup"`, even though this scan's own internal
            // `dir_part`/`dir_amiga_path` is fully qualified (`"SYS:S/"`).
            (ensure_trailing_sep(&cwd), String::new(), pat_str.as_str())
        }
    };
    // A name on a volume held in a disk image is Latin-1, so the pattern is
    // too; a host name is UTF-8.
    let pattern_bytes = if dos.names_device_volume(&pat_str) {
        crate::dosdev::latin1_bytes(name_part)
    } else {
        name_part.as_bytes().to_vec()
    };
    let (pattern_node, has_wild) =
        dospattern::parse(&pattern_bytes).map_err(|_| crate::dosargs::ERROR_BAD_TEMPLATE)?;

    if !has_wild {
        let bptr = dos
            .lock(heap, mem, &pat_str, SHARED_LOCK)
            .map_err(lock_error)?;
        let addr = addr_from_bptr(bptr);
        let entry = dos.locks.get(&addr).expect("just locked").clone();
        let device = dos.is_device_lock(addr);
        let is_dir = match dos.dev_lock_is_dir(addr) {
            Some(Ok(is_dir)) => is_dir,
            Some(Err(code)) => {
                dos.unlock(heap, addr);
                return Err(code);
            }
            None => entry.host_path.is_dir(),
        };
        let size = if is_dir || device {
            0
        } else {
            std::fs::metadata(&entry.host_path)
                .map(|m| m.len() as u32)
                .unwrap_or(0)
        };
        let display_name = anchor_display_name(&entry.amiga_path);
        let achain_addr = match alloc_achain(heap, mem) {
            Ok(a) => a,
            Err(e) => {
                dos.unlock(heap, addr);
                return Err(e);
            }
        };
        mem.write_u32(achain_addr + AN_LOCK_OFFSET, bptr);
        // The caller's own literal pattern text, verbatim -- a
        // non-wildcard `MatchFirst`'s `ap_Buf` is just `pat_str` itself
        // on real hardware (issue #46), not this module's internal
        // `VFS`-qualified `entry.amiga_path`.
        if let Err(e) = write_match_result(
            mem,
            ap_addr,
            achain_addr,
            &display_name,
            is_dir,
            size,
            &pat_str,
            &entry.host_path,
            dos.sidecars_on(&entry.host_path),
            device.then_some((&*dos, addr, None)),
        ) {
            // The scan state isn't stored yet, so MatchEnd could never
            // free these: release the AChain and the lock here (a small
            // `ap_Strlen` made this return ERROR_BUFFER_OVERFLOW and
            // leak both -- issue #362).
            let _ = heap.free(achain_addr);
            dos.unlock(heap, addr);
            return Err(e);
        }
        mem.write_u32(ap_addr + AP_BASE_OFFSET, achain_addr);
        mem.write_u32(ap_addr + AP_LAST_OFFSET, achain_addr);

        let level = ScanLevel {
            achain_addr,
            dir_lock_addr: addr,
            // The matched object's *own* path (not its parent): this
            // level has no real entries (see below), so nothing else
            // ever joins a name onto this -- `match_next_inner`'s Step 1
            // uses it verbatim (via `direct_self`) as the descend
            // target when the caller sets `APF_DODIR`.
            dir_amiga_path: entry.amiga_path.clone(),
            display_prefix: pat_str.clone(),
            dir_host_path: entry.host_path,
            self_name: display_name.clone(),
            // Deliberately empty: this level doesn't scan a directory's
            // children, it *is* the matched object. A further
            // `MatchNext` either descends into it (Step 1, gated on
            // `direct_self` + `APF_DODIR`) or -- with empty `entries`
            // and only one level -- reports `ERROR_NO_MORE_ENTRIES`.
            entries: vec![],
            cursor: 0,
        };
        // Even a bare, non-wildcard directory match can be descended
        // into: real AmigaDOS's `List DIR:` (no wildcard at all) still
        // lists `DIR:`'s contents once the caller sets `APF_DODIR` after
        // seeing the match is a directory (confirmed against the real
        // Workbench 3.1.4 `List` binary, which does exactly this). Once
        // descended, the applicable pattern is "everything" (`#?`), not
        // the original bare name -- there was no wildcard to re-apply.
        let all_pattern = dospattern::parse(b"#?")
            .expect("#? is always a valid pattern")
            .0;
        dos.anchor_states.insert(
            ap_addr,
            AnchorMatchState {
                pattern: Some(all_pattern),
                levels: vec![level],
                pending_entry: Some((display_name, is_dir)),
                direct_self: true,
            },
        );
        return Ok(());
    }

    let (bptr, addr, host_path) = lock_dir(heap, mem, dos, &dir_part)?;
    let entries = match list_entries(dos, addr, &host_path, &pattern_node) {
        Ok(e) => e,
        Err(code) => {
            dos.unlock(heap, addr);
            return Err(code);
        }
    };
    if entries.is_empty() {
        dos.unlock(heap, addr);
        return Err(ERROR_NO_MORE_ENTRIES);
    }

    let achain_addr = match alloc_achain(heap, mem) {
        Ok(a) => a,
        Err(e) => {
            dos.unlock(heap, addr);
            return Err(e);
        }
    };
    mem.write_u32(achain_addr + AN_LOCK_OFFSET, bptr);
    let (name0, is_dir0) = entries[0].clone();
    let display_path0 = join_amiga(&display_dir_part, &name0);
    let host_path0 = host_path.join(&name0);
    let device0 = dos.is_device_lock(addr);
    let size0 = if is_dir0 || device0 {
        0
    } else {
        std::fs::metadata(&host_path0)
            .map(|m| m.len() as u32)
            .unwrap_or(0)
    };
    if let Err(e) = write_match_result(
        mem,
        ap_addr,
        achain_addr,
        &name0,
        is_dir0,
        size0,
        &display_path0,
        &host_path0,
        dos.sidecars_on(&host_path0),
        device0.then_some((&*dos, addr, Some(name0.as_str()))),
    ) {
        // See the non-wildcard path above: nothing stored yet, so release
        // the AChain and the directory lock now.
        let _ = heap.free(achain_addr);
        dos.unlock(heap, addr);
        return Err(e);
    }
    mem.write_u32(ap_addr + AP_BASE_OFFSET, achain_addr);
    mem.write_u32(ap_addr + AP_LAST_OFFSET, achain_addr);
    set_flag_bit(mem, ap_addr, APF_ITSWILD, true);

    let self_name = anchor_display_name(&dir_part);
    let level = ScanLevel {
        achain_addr,
        dir_lock_addr: addr,
        dir_amiga_path: dir_part,
        display_prefix: display_dir_part,
        dir_host_path: host_path,
        self_name,
        entries,
        cursor: 1,
    };
    dos.anchor_states.insert(
        ap_addr,
        AnchorMatchState {
            pattern: Some(pattern_node),
            levels: vec![level],
            pending_entry: Some((name0, is_dir0)),
            direct_self: false,
        },
    );
    Ok(())
}

fn match_next(
    heap: &mut GuestHeap,
    mem: &mut dyn AddressSpace,
    dos: &mut DosState,
    ap_addr: u32,
) -> Result<(), i32> {
    let Some(mut state) = dos.anchor_states.remove(&ap_addr) else {
        return Err(ERROR_NO_MORE_ENTRIES);
    };
    let result = match_next_inner(heap, mem, dos, ap_addr, &mut state);
    dos.anchor_states.insert(ap_addr, state);
    result
}

fn match_next_inner(
    heap: &mut GuestHeap,
    mem: &mut dyn AddressSpace,
    dos: &mut DosState,
    ap_addr: u32,
    state: &mut AnchorMatchState,
) -> Result<(), i32> {
    // Step 1: a directory-entering descent, if the previous match was a
    // directory and the caller has since set APF_DODIR.
    let mut entered_directory = false;
    if let Some(pattern) = &state.pattern
        && let Some((name, true)) = state.pending_entry.take()
    {
        let flags = mem.read_u8(ap_addr + AP_FLAGS_OFFSET);
        if flags & APF_DODIR != 0 {
            let top = state.levels.last().expect("non-empty by construction");
            // `direct_self`: `top` *is* the matched object (an empty,
            // synthetic level -- see `match_first`'s non-wildcard
            // branch), so its own path is already the descend target
            // verbatim; there's no separate parent to join `name` onto
            // (a bare volume root like `"WORK:"` has no such
            // decomposition at all). Otherwise `name` is a real child
            // found while scanning `top`, joined onto its path as usual.
            let child_amiga = if state.direct_self {
                ensure_trailing_sep(&top.dir_amiga_path)
            } else {
                join_amiga(&top.dir_amiga_path, &format!("{name}/"))
            };
            // Same construction as `child_amiga`, but from `display_prefix`
            // -- keeps a scan that started unqualified (see that field's
            // own doc) unqualified at every further `APF_DODIR` depth too.
            let child_display = if state.direct_self {
                ensure_trailing_sep(&top.display_prefix)
            } else {
                join_amiga(&top.display_prefix, &format!("{name}/"))
            };
            state.direct_self = false;
            let old_top_achain = top.achain_addr;

            let (bptr, addr, host_path) = lock_dir(heap, mem, dos, &child_amiga)?;
            let entries = list_entries(dos, addr, &host_path, pattern).unwrap_or_default();

            let achain_addr = alloc_achain(heap, mem)?;
            mem.write_u32(achain_addr + AN_LOCK_OFFSET, bptr);
            mem.write_u32(achain_addr + AN_PARENT_OFFSET, old_top_achain);
            mem.write_u32(ap_addr + AP_LAST_OFFSET, achain_addr);
            set_flag_bit(mem, ap_addr, APF_DODIR, false);
            set_flag_bit(mem, ap_addr, APF_DIR_CHANGED, true);
            entered_directory = true;

            state.levels.push(ScanLevel {
                achain_addr,
                dir_lock_addr: addr,
                dir_amiga_path: child_amiga,
                display_prefix: child_display,
                dir_host_path: host_path,
                self_name: name,
                entries,
                cursor: 0,
            });
        }
    }

    // Step 2: return the next entry at the current level, or (if it's
    // exhausted) cascade-pop one level and signal APF_DIDDIR -- either
    // way this settles the call; a level that pops empty into another
    // empty level is resolved by the *next* MatchNext call, not this
    // one, matching the NDK's own documented one-event-per-call
    // behavior.
    let level = state.levels.last_mut().expect("non-empty by construction");
    if let Some((name, is_dir)) = level.entries.get(level.cursor).cloned() {
        level.cursor += 1;
        let display_path = join_amiga(&level.display_prefix, &name);
        let host_path = level.dir_host_path.join(&name);
        let achain_addr = level.achain_addr;
        let dir_lock_addr = level.dir_lock_addr;
        let device = dos.is_device_lock(dir_lock_addr);
        let size = if is_dir || device {
            0
        } else {
            std::fs::metadata(&host_path)
                .map(|m| m.len() as u32)
                .unwrap_or(0)
        };
        write_match_result(
            mem,
            ap_addr,
            achain_addr,
            &name,
            is_dir,
            size,
            &display_path,
            &host_path,
            dos.sidecars_on(&host_path),
            device.then_some((&*dos, dir_lock_addr, Some(name.as_str()))),
        )?;
        // Same directory as the previous iteration -- per the RKRM,
        // `APF_DirChanged` "is also cleared if the directory is the
        // same as in the previous iteration" (it isn't self-clearing
        // like `APF_DIDDIR`, so this runtime has to do it explicitly).
        // Skipped if Step 1 *just* entered this directory in this same
        // call -- that's a real change, not a same-directory iteration.
        if !entered_directory {
            set_flag_bit(mem, ap_addr, APF_DIR_CHANGED, false);
        }
        if state.pattern.is_some() {
            state.pending_entry = Some((name, is_dir));
        }
        return Ok(());
    }

    if state.levels.len() == 1 {
        return Err(ERROR_NO_MORE_ENTRIES);
    }
    let finished = state.levels.pop().expect("len() > 1 just checked");
    let parent = state.levels.last().expect("len() > 1 just checked");
    let parent_achain = parent.achain_addr;
    // `finished.display_prefix` is already this level's own full display
    // path (the invariant every `ScanLevel` maintains) -- using it
    // directly avoids re-deriving it via `join_amiga(parent,
    // finished.self_name)`, which breaks when `finished` was reached via
    // `direct_self` descent (its path isn't `parent.display_prefix +
    // self_name` at all, e.g. a bare volume root like `"WORK:"`).
    let display_path = finished.display_prefix.clone();
    mem.write_u32(ap_addr + AP_LAST_OFFSET, parent_achain);
    // Restore ap_Info to the just-exited directory's own descriptor
    // (see ScanLevel::self_name's doc) before signaling APF_DIDDIR.
    // Before the lock goes: for a volume held in a disk image the block is
    // read from it.
    let finished_device = dos.is_device_lock(finished.dir_lock_addr);
    let restored = write_match_result(
        mem,
        ap_addr,
        parent_achain,
        &finished.self_name,
        true,
        0,
        &display_path,
        &finished.dir_host_path,
        dos.sidecars_on(&finished.dir_host_path),
        finished_device.then_some((&*dos, finished.dir_lock_addr, None)),
    );
    dos.unlock(heap, finished.dir_lock_addr);
    // This level's AChain is no longer reachable from `ap_Last` (set to
    // the parent's just above), so it can go.
    let _ = heap.free(finished.achain_addr);
    restored?;
    set_flag_bit(mem, ap_addr, APF_DIDDIR, true);
    // Leaving a directory is a directory change too (see the doc note
    // on the entry-return path above).
    set_flag_bit(mem, ap_addr, APF_DIR_CHANGED, true);
    state.pending_entry = None;
    Ok(())
}

fn match_end(heap: &mut GuestHeap, mem: &mut dyn AddressSpace, dos: &mut DosState, ap_addr: u32) {
    if let Some(state) = dos.anchor_states.remove(&ap_addr) {
        for level in state.levels {
            dos.unlock(heap, level.dir_lock_addr);
            // Real MatchEnd frees every AChain the walk allocated; they
            // were never freed here at all (issue #362).
            let _ = heap.free(level.achain_addr);
        }
        // Real MatchEnd clears the chain pointers it freed; left set, a
        // guest looking at them (or calling MatchEnd twice) reads recycled
        // heap memory.
        mem.write_u32(ap_addr + AP_BASE_OFFSET, 0);
        mem.write_u32(ap_addr + AP_LAST_OFFSET, 0);
    }
}

/// `MatchFirst` (`D1` = pattern `CString*`, `D2` = `AnchorPath*`,
/// caller-allocated and initialized per the module docs). `D0` =
/// `0` on success (an `IoErr()`-style error code otherwise -- `D0`
/// itself carries the error, unlike most `dos.library` calls). Real
/// `MatchFirst` *also* leaves the same code in `IoErr()` on failure --
/// found missing while running the real `Sort` command (Workbench
/// 3.1.4 `C:`), whose own source checks `IoErr() != ERROR_NO_MORE_ENTRIES`
/// after a failing `MatchNext` rather than comparing `D0` directly (a
/// real, common AmigaDOS idiom, not a quirk of this one program); with
/// `IoErr()` left stale from an earlier, unrelated call, that comparison
/// saw the wrong code and printed a bogus `PrintFault` for what should
/// have been silent, successful loop termination.
fn match_first_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let pat_ptr = ctx.cpu.data_register(DataRegister(1));
    let ap_addr = ctx.cpu.data_register(DataRegister(2));
    let pat_bytes = read_c_string(ctx.mem, pat_ptr);
    let result = match_first(ctx.heap, ctx.mem, ctx.dos, &pat_bytes, ap_addr);
    ctx.cpu.set_data_register(
        DataRegister(0),
        match result {
            Ok(()) => 0,
            Err(code) => {
                ctx.dos.set_io_err(code);
                code as u32
            }
        },
    );
    Ok(())
}

/// `MatchNext` (`D1` = `AnchorPath*`). `D0` = `0` on success (error code
/// otherwise), same convention -- including the `IoErr()` side effect on
/// failure -- as [`match_first_handler`].
fn match_next_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let ap_addr = ctx.cpu.data_register(DataRegister(1));
    let result = match_next(ctx.heap, ctx.mem, ctx.dos, ap_addr);
    ctx.cpu.set_data_register(
        DataRegister(0),
        match result {
            Ok(()) => 0,
            Err(code) => {
                ctx.dos.set_io_err(code);
                code as u32
            }
        },
    );
    Ok(())
}

/// `MatchEnd` (`D1` = `AnchorPath*`). No return value.
fn match_end_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let ap_addr = ctx.cpu.data_register(DataRegister(1));
    match_end(ctx.heap, ctx.mem, ctx.dos, ap_addr);
    Ok(())
}

/// Registers `MatchFirst`/`MatchNext`/`MatchEnd` onto [`DOS_LIBRARY_BASE`],
/// looked up by name through [`DOS_LVOS`]. Called from
/// [`crate::dispatch::Runtime::new`] alongside the other `dos.library`
/// registrations.
pub fn register_dosanchor_handlers<C: Cpu + 'static>(
    table: &mut LibraryTable<C>,
    mem: &mut C::Memory,
) {
    macro_rules! reg {
        ($name:literal, $handler:expr) => {
            table
                .register_by_name(
                    mem,
                    DOS_LIBRARY_BASE,
                    DOS_LVOS,
                    "dos.library",
                    $name,
                    $handler,
                )
                .unwrap_or_else(|e| panic!("{} should be in DOS_LVOS: {e}", $name));
        };
    }
    reg!("MatchFirst", match_first_handler::<C>);
    reg!("MatchNext", match_next_handler::<C>);
    reg!("MatchEnd", match_end_handler::<C>);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::FlatMemory;
    use crate::vfs::{Vfs, VfsConfig};
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let path = std::env::temp_dir().join(format!("volamos-dosanchor-test-{tag}-{pid}-{n}"));
            fs::create_dir_all(&path).expect("create temp dir");
            TempDir { path }
        }
        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn vfs_over(root: &Path) -> Vfs {
        Vfs::new(VfsConfig {
            volumes: vec![("SYS".to_string(), root.to_path_buf())],
            assigns: vec![],
            auto_assign_root: None,
            cwd: "SYS:".to_string(),
            ..Default::default()
        })
        .expect("build vfs")
    }

    fn setup(root: &Path) -> (GuestHeap, FlatMemory, DosState) {
        let heap = GuestHeap::new(0x1000, 0x40000);
        let mem = FlatMemory::new(0x40000);
        let dos = DosState::new(Some(vfs_over(root)));
        (heap, mem, dos)
    }

    /// Allocates and zeroes an `AnchorPath` with room for a `strlen`-byte
    /// `ap_Buf` tail, setting `ap_Strlen` accordingly.
    fn alloc_ap(heap: &mut GuestHeap, mem: &mut FlatMemory, strlen: u16) -> u32 {
        let size = AP_BUF_OFFSET + u32::from(strlen);
        let addr = heap.alloc(&mut *mem, size).unwrap();
        for i in 0..size {
            mem.write_u8(addr + i, 0);
        }
        mem.write_u16(addr + AP_STRLEN_OFFSET, strlen);
        addr
    }

    fn fib_name(mem: &FlatMemory, ap_addr: u32) -> Vec<u8> {
        read_c_string(mem, ap_addr + AP_INFO_OFFSET + 8) // FIB_FILENAME_OFFSET
    }

    fn flags(mem: &FlatMemory, ap_addr: u32) -> u8 {
        mem.read_u8(ap_addr + AP_FLAGS_OFFSET)
    }

    // --- volumes held in disk images (issue #461) ---

    /// A runtime with the FFS test volume mounted as `DH0:`.
    fn setup_device() -> (GuestHeap, FlatMemory, DosState) {
        let (heap, mem, mut dos) = setup(&std::env::temp_dir());
        let disk = crate::diskimage::MemBlockDevice::from_bytes(
            crate::ffsvol::tests::build_test_volume(),
            false,
        );
        let vol = crate::ffsvol::FfsVolume::open(
            std::rc::Rc::new(std::cell::RefCell::new(disk)),
            true,
            None,
        )
        .unwrap();
        dos.mount_device_volume("DH0", std::rc::Rc::new(std::cell::RefCell::new(vol)))
            .unwrap();
        (heap, mem, dos)
    }

    fn fib_size(mem: &FlatMemory, ap_addr: u32) -> u32 {
        mem.read_u32(ap_addr + AP_INFO_OFFSET + 124)
    }

    #[test]
    fn a_wildcard_scan_of_a_device_volume_lists_the_matching_entries_sorted() {
        let (mut heap, mut mem, mut dos) = setup_device();
        let ap = alloc_ap(&mut heap, &mut mem, 64);

        match_first(&mut heap, &mut mem, &mut dos, b"DH0:#?.txt", ap).expect("match");
        assert_eq!(fib_name(&mem, ap), b"readme.txt");
        assert_eq!(fib_size(&mem, ap), 13, "the size comes from the filesystem");
        assert_eq!(read_c_string(&mem, ap + AP_BUF_OFFSET), b"DH0:readme.txt");
        assert_ne!(flags(&mem, ap) & APF_ITSWILD, 0);

        match_next(&mut heap, &mut mem, &mut dos, ap).expect("second");
        assert_eq!(fib_name(&mem, ap), b"secret.txt");
        assert_eq!(
            mem.read_u32(ap + AP_INFO_OFFSET + 116),
            amiga_ffs::meta::FIBF_ARCHIVE,
            "fib_Protection"
        );
        assert_eq!(
            read_c_string(&mem, ap + AP_INFO_OFFSET + 144),
            b"a test comment"
        );

        // A name on the disk is Latin-1: the guest gets the byte 0xE9, not
        // its UTF-8 spelling, in both `fib_FileName` and `ap_Buf`.
        match_next(&mut heap, &mut mem, &mut dos, ap).expect("third");
        assert_eq!(fib_name(&mem, ap), b"\xE9dit.txt");
        assert_eq!(read_c_string(&mem, ap + AP_BUF_OFFSET), b"DH0:\xE9dit.txt");

        assert_eq!(
            match_next(&mut heap, &mut mem, &mut dos, ap),
            Err(ERROR_NO_MORE_ENTRIES)
        );
        match_end(&mut heap, &mut mem, &mut dos, ap);
        assert!(dos.locks.is_empty() && dos.dev.locks.is_empty());
    }

    #[test]
    fn a_latin1_pattern_matches_a_latin1_name_on_a_device_volume() {
        let (mut heap, mut mem, mut dos) = setup_device();
        let ap = alloc_ap(&mut heap, &mut mem, 64);
        // The guest's bytes: 0xE9 then a wildcard.
        match_first(&mut heap, &mut mem, &mut dos, b"DH0:\xE9#?", ap).expect("match");
        assert_eq!(fib_name(&mem, ap), b"\xE9dit.txt");
        assert_eq!(read_c_string(&mem, ap + AP_BUF_OFFSET), b"DH0:\xE9dit.txt");
        match_end(&mut heap, &mut mem, &mut dos, ap);
    }

    #[test]
    fn a_decomposed_pattern_matches_the_latin1_name_on_a_device_volume() {
        // Issue #529: the pattern as a guest builds it from a macOS host
        // listing, `e` and U+0301 for the disk's 0xE9.
        let (mut heap, mut mem, mut dos) = setup_device();
        let ap = alloc_ap(&mut heap, &mut mem, 64);
        let pattern = "DH0:e\u{301}#?".as_bytes();
        match_first(&mut heap, &mut mem, &mut dos, pattern, ap).expect("match");
        assert_eq!(fib_name(&mem, ap), b"\xE9dit.txt");
        assert_eq!(read_c_string(&mem, ap + AP_BUF_OFFSET), b"DH0:\xE9dit.txt");
        match_end(&mut heap, &mut mem, &mut dos, ap);
        // And with no wildcard, where the name is locked directly.
        let ap = alloc_ap(&mut heap, &mut mem, 64);
        let name = "DH0:e\u{301}dit.txt".as_bytes();
        match_first(&mut heap, &mut mem, &mut dos, name, ap).expect("match");
        assert_eq!(fib_name(&mem, ap), b"\xE9dit.txt");
        match_end(&mut heap, &mut mem, &mut dos, ap);
    }

    #[test]
    fn a_pattern_nothing_on_a_device_volume_matches_is_no_more_entries() {
        let (mut heap, mut mem, mut dos) = setup_device();
        let ap = alloc_ap(&mut heap, &mut mem, 0);
        assert_eq!(
            match_first(&mut heap, &mut mem, &mut dos, b"DH0:#?.zzz", ap),
            Err(ERROR_NO_MORE_ENTRIES)
        );
        assert!(dos.locks.is_empty() && dos.dev.locks.is_empty());
    }

    #[test]
    fn a_name_with_no_wildcard_on_a_device_volume_is_locked_directly() {
        let (mut heap, mut mem, mut dos) = setup_device();
        let ap = alloc_ap(&mut heap, &mut mem, 0);
        match_first(&mut heap, &mut mem, &mut dos, b"DH0:big.dat", ap).expect("match");
        assert_eq!(fib_name(&mem, ap), b"big.dat");
        assert_eq!(fib_size(&mem, ap), 512 * 3 + 17);
        let missing = alloc_ap(&mut heap, &mut mem, 0);
        assert_eq!(
            match_first(&mut heap, &mut mem, &mut dos, b"DH0:nothing", missing),
            Err(ERROR_OBJECT_NOT_FOUND)
        );
        match_end(&mut heap, &mut mem, &mut dos, ap);
    }

    #[test]
    fn the_root_of_a_device_volume_reports_a_blank_name_like_any_volume_root() {
        let (mut heap, mut mem, mut dos) = setup_device();
        let ap = alloc_ap(&mut heap, &mut mem, 0);
        match_first(&mut heap, &mut mem, &mut dos, b"DH0:", ap).expect("match");
        assert_eq!(fib_name(&mem, ap), b"");
        match_end(&mut heap, &mut mem, &mut dos, ap);
    }

    #[test]
    fn dodir_descends_into_a_directory_on_a_device_volume_and_signals_diddir() {
        let (mut heap, mut mem, mut dos) = setup_device();
        let ap = alloc_ap(&mut heap, &mut mem, 64);
        let mut seen = Vec::new();
        match_first(&mut heap, &mut mem, &mut dos, b"DH0:#?", ap).expect("match");
        loop {
            let name = String::from_utf8_lossy(&fib_name(&mem, ap)).into_owned();
            let is_dir = mem.read_u32(ap + AP_INFO_OFFSET + 4) as i32 > 0;
            if flags(&mem, ap) & APF_DIDDIR != 0 {
                seen.push(format!("leaving {name}"));
            } else {
                seen.push(name.clone());
                if is_dir {
                    set_flag_bit(&mut mem, ap, APF_DODIR, true);
                }
            }
            if match_next(&mut heap, &mut mem, &mut dos, ap) == Err(ERROR_NO_MORE_ENTRIES) {
                break;
            }
        }
        assert!(seen.contains(&"nested.txt".to_string()), "{seen:?}");
        let sub = seen.iter().position(|n| n == "sub").unwrap();
        let nested = seen.iter().position(|n| n == "nested.txt").unwrap();
        let leaving = seen.iter().position(|n| n == "leaving sub").unwrap();
        assert!(sub < nested && nested < leaving, "{seen:?}");
        match_end(&mut heap, &mut mem, &mut dos, ap);
        assert!(dos.locks.is_empty() && dos.dev.locks.is_empty());
    }

    #[test]
    fn a_bare_pattern_is_matched_in_the_device_current_directory() {
        let (mut heap, mut mem, mut dos) = setup_device();
        let sub = dos
            .lock(&mut heap, &mut mem, "DH0:sub", SHARED_LOCK)
            .unwrap();
        dos.current_dir(addr_from_bptr(sub)).unwrap();
        let ap = alloc_ap(&mut heap, &mut mem, 64);
        match_first(&mut heap, &mut mem, &mut dos, b"#?", ap).expect("match");
        assert_eq!(fib_name(&mem, ap), b"nested.txt");
        assert_eq!(
            read_c_string(&mem, ap + AP_BUF_OFFSET),
            b"nested.txt",
            "a bare pattern reports an unqualified ap_Buf"
        );
        match_end(&mut heap, &mut mem, &mut dos, ap);
    }

    #[test]
    fn non_wildcard_match_locks_the_object_directly() {
        let tmp = TempDir::new("nonwild");
        fs::write(tmp.path().join("hello.txt"), b"hi").unwrap();
        let (mut heap, mut mem, mut dos) = setup(tmp.path());
        let ap = alloc_ap(&mut heap, &mut mem, 0);

        match_first(&mut heap, &mut mem, &mut dos, b"SYS:hello.txt", ap).expect("match");
        assert_eq!(fib_name(&mem, ap), b"hello.txt");
        assert_eq!(
            mem.read_u32(ap + AP_BASE_OFFSET),
            mem.read_u32(ap + AP_LAST_OFFSET)
        );
        assert_eq!(flags(&mem, ap) & APF_ITSWILD, 0, "no wildcard was used");

        let err = match_next(&mut heap, &mut mem, &mut dos, ap).unwrap_err();
        assert_eq!(err, ERROR_NO_MORE_ENTRIES);

        match_end(&mut heap, &mut mem, &mut dos, ap);
        assert!(dos.locks.is_empty());
    }

    #[test]
    fn non_wildcard_missing_object_is_object_not_found() {
        let tmp = TempDir::new("nonwild-missing");
        let (mut heap, mut mem, mut dos) = setup(tmp.path());
        let ap = alloc_ap(&mut heap, &mut mem, 0);
        let err = match_first(&mut heap, &mut mem, &mut dos, b"SYS:missing.txt", ap).unwrap_err();
        assert_eq!(err, ERROR_OBJECT_NOT_FOUND);
    }

    #[test]
    fn an_object_that_cannot_be_locked_is_in_use_or_not_found() {
        let tmp = TempDir::new("match-in-use");
        let (mut heap, mut mem, mut dos) = setup(tmp.path());
        let ap = alloc_ap(&mut heap, &mut mem, 0);
        dos.open(
            &mut heap,
            &mut mem,
            "SYS:log.txt",
            crate::dosfile::MODE_NEWFILE,
        )
        .unwrap();
        for (pattern, error) in [
            (&b"SYS:log.txt"[..], ERROR_OBJECT_IN_USE),
            (b"SYS:log.txt/#?", ERROR_OBJECT_IN_USE),
            (b"SYS:nodir/log.txt", ERROR_OBJECT_NOT_FOUND),
            (b"SYS:nodir/#?", ERROR_OBJECT_NOT_FOUND),
        ] {
            assert_eq!(
                match_first(&mut heap, &mut mem, &mut dos, pattern, ap),
                Err(error),
                "{}",
                String::from_utf8_lossy(pattern)
            );
        }
    }

    #[test]
    fn wildcard_match_iterates_sorted_filtered_entries() {
        let tmp = TempDir::new("wildcard");
        fs::create_dir(tmp.path().join("work")).unwrap();
        fs::write(tmp.path().join("work/b.txt"), b"b").unwrap();
        fs::write(tmp.path().join("work/a.txt"), b"a").unwrap();
        fs::write(tmp.path().join("work/c.txt"), b"c").unwrap();
        fs::write(tmp.path().join("work/skip.dat"), b"x").unwrap();
        let (mut heap, mut mem, mut dos) = setup(tmp.path());
        let ap = alloc_ap(&mut heap, &mut mem, 0);

        match_first(&mut heap, &mut mem, &mut dos, b"SYS:work/#?.txt", ap).expect("match");
        assert_eq!(fib_name(&mem, ap), b"a.txt");
        assert_ne!(flags(&mem, ap) & APF_ITSWILD, 0, "pattern had a wildcard");

        match_next(&mut heap, &mut mem, &mut dos, ap).expect("second");
        assert_eq!(fib_name(&mem, ap), b"b.txt");

        match_next(&mut heap, &mut mem, &mut dos, ap).expect("third");
        assert_eq!(fib_name(&mem, ap), b"c.txt");

        let err = match_next(&mut heap, &mut mem, &mut dos, ap).unwrap_err();
        assert_eq!(err, ERROR_NO_MORE_ENTRIES);

        match_end(&mut heap, &mut mem, &mut dos, ap);
        assert!(dos.locks.is_empty());
    }

    #[test]
    fn wildcard_match_hides_uaem_sidecar_files() {
        let tmp = TempDir::new("wildcard-uaem");
        fs::create_dir(tmp.path().join("work")).unwrap();
        fs::write(tmp.path().join("work/a.txt"), b"a").unwrap();
        fs::write(
            tmp.path().join("work/a.txt.uaem"),
            b"----rwed 1978-01-01 00:00:00.00\n",
        )
        .unwrap();
        let (mut heap, mut mem, mut dos) = setup(tmp.path());
        let ap = alloc_ap(&mut heap, &mut mem, 0);

        match_first(&mut heap, &mut mem, &mut dos, b"SYS:work/#?", ap).expect("match");
        assert_eq!(fib_name(&mem, ap), b"a.txt");

        let err = match_next(&mut heap, &mut mem, &mut dos, ap).unwrap_err();
        assert_eq!(
            err, ERROR_NO_MORE_ENTRIES,
            "the .uaem sidecar should never appear"
        );
    }

    #[test]
    fn wildcard_no_match_is_no_more_entries() {
        let tmp = TempDir::new("wildcard-empty");
        fs::create_dir(tmp.path().join("work")).unwrap();
        fs::write(tmp.path().join("work/x.dat"), b"x").unwrap();
        let (mut heap, mut mem, mut dos) = setup(tmp.path());
        let ap = alloc_ap(&mut heap, &mut mem, 0);
        let err = match_first(&mut heap, &mut mem, &mut dos, b"SYS:work/#?.txt", ap).unwrap_err();
        assert_eq!(err, ERROR_NO_MORE_ENTRIES);
        // MatchFirst's own failure path must not leave a dangling lock.
        assert!(dos.locks.is_empty());
    }

    #[test]
    fn ap_buf_is_filled_with_the_full_path_when_strlen_is_set() {
        let tmp = TempDir::new("apbuf");
        fs::write(tmp.path().join("hello.txt"), b"hi").unwrap();
        let (mut heap, mut mem, mut dos) = setup(tmp.path());
        let ap = alloc_ap(&mut heap, &mut mem, 64);

        match_first(&mut heap, &mut mem, &mut dos, b"SYS:hello.txt", ap).expect("match");
        let path = read_c_string(&mem, ap + AP_BUF_OFFSET);
        // The caller's own literal pattern text, verbatim -- confirmed
        // against real Kickstart 3.1 hardware (issue #46; see
        // `write_match_result`'s own doc for the full story, including
        // why this reverses issue #14's original conclusion).
        assert_eq!(path, b"SYS:hello.txt");
    }

    #[test]
    fn ap_buf_has_no_device_qualifier_for_a_bare_cwd_relative_pattern() {
        // Confirmed against real Kickstart 3.1 hardware (issue #46): a
        // pattern with no device or path prefix at all reports `ap_Buf`
        // with no qualification either, matching `fib_FileName` exactly
        // -- even though this scan's own internal resolution is fully
        // qualified (`SYS:hello.txt` on disk).
        let tmp = TempDir::new("apbuf-relative");
        fs::write(tmp.path().join("hello.txt"), b"hi").unwrap();
        let (mut heap, mut mem, mut dos) = setup(tmp.path());
        let ap = alloc_ap(&mut heap, &mut mem, 64);

        match_first(&mut heap, &mut mem, &mut dos, b"hello.txt", ap).expect("match");
        let path = read_c_string(&mem, ap + AP_BUF_OFFSET);
        assert_eq!(path, b"hello.txt");
    }

    #[test]
    fn ap_buf_for_a_wildcard_scan_keeps_the_callers_own_device_prefix() {
        // Confirmed against real Kickstart 3.1 hardware (issue #46):
        // amitools' own dos_match_gcc scanning "sys:" reports ap_Buf
        // entries like "sys:c" (lowercase, matching the caller's own
        // typed case), not the bare "c" this used to report.
        let tmp = TempDir::new("apbuf-wildcard");
        fs::create_dir(tmp.path().join("sub")).unwrap();
        let (mut heap, mut mem, mut dos) = setup(tmp.path());
        let ap = alloc_ap(&mut heap, &mut mem, 64);

        match_first(&mut heap, &mut mem, &mut dos, b"sys:#?", ap).expect("match");
        let path = read_c_string(&mem, ap + AP_BUF_OFFSET);
        assert_eq!(path, b"sys:sub");
    }

    #[test]
    fn fib_filename_is_blank_for_a_bare_volume_root_match() {
        // Confirmed against real Kickstart 3.1 hardware (issue #58):
        // MatchFirst("sys:", ...)'s own two volume-root reports both
        // have a blank fib_FileName -- unlike a plain Lock("SYS:")/
        // Examine(), which (confirmed on the same real hardware)
        // reports "SYS" for the very same volume root. AnchorPath's own
        // reporting convention differs from Examine()'s -- see
        // anchor_display_name's own doc.
        let tmp = TempDir::new("root-fib-filename");
        fs::create_dir(tmp.path().join("sub")).unwrap();
        let (mut heap, mut mem, mut dos) = setup(tmp.path());
        let ap = alloc_ap(&mut heap, &mut mem, 64);

        // "SYS:" alone has no wildcard, so this takes the non-wildcard
        // (Lock-the-object-directly) branch -- the volume root itself.
        match_first(&mut heap, &mut mem, &mut dos, b"SYS:", ap).expect("match");
        assert_eq!(fib_name(&mem, ap), b"");
    }

    #[test]
    fn ap_buf_overflow_is_reported_but_still_truncated() {
        let tmp = TempDir::new("apbuf-overflow");
        fs::write(tmp.path().join("hello.txt"), b"hi").unwrap();
        let (mut heap, mut mem, mut dos) = setup(tmp.path());
        let ap = alloc_ap(&mut heap, &mut mem, 4); // "SYS:hello.txt" doesn't fit in 4

        let err = match_first(&mut heap, &mut mem, &mut dos, b"SYS:hello.txt", ap).unwrap_err();
        assert_eq!(err, ERROR_BUFFER_OVERFLOW);
        // The FIB itself should still have been filled in correctly.
        assert_eq!(fib_name(&mem, ap), b"hello.txt");
    }

    #[test]
    fn dir_changed_flag_is_set_on_transitions_and_cleared_within_a_directory() {
        // Real List (and other callers) uses APF_DirChanged to decide
        // when to print a new "Directory ..." header -- confirmed
        // against the real Workbench 3.1.4 List binary, which printed a
        // fresh header for *every entry* until this flag was correctly
        // cleared between same-directory iterations.
        let tmp = TempDir::new("dirchanged");
        fs::create_dir(tmp.path().join("work")).unwrap();
        fs::write(tmp.path().join("work/a.txt"), b"a").unwrap();
        fs::write(tmp.path().join("work/b.txt"), b"b").unwrap();
        let (mut heap, mut mem, mut dos) = setup(tmp.path());
        let ap = alloc_ap(&mut heap, &mut mem, 0);

        match_first(&mut heap, &mut mem, &mut dos, b"SYS:work", ap).expect("match");
        set_flag_bit(&mut mem, ap, APF_DODIR, true);

        match_next(&mut heap, &mut mem, &mut dos, ap).expect("descend into work/");
        assert_eq!(fib_name(&mem, ap), b"a.txt");
        assert_ne!(
            flags(&mem, ap) & APF_DIR_CHANGED,
            0,
            "entering a directory should set DirChanged"
        );

        match_next(&mut heap, &mut mem, &mut dos, ap).expect("second entry, same dir");
        assert_eq!(fib_name(&mem, ap), b"b.txt");
        assert_eq!(
            flags(&mem, ap) & APF_DIR_CHANGED,
            0,
            "same directory as the previous iteration should clear DirChanged"
        );

        match_next(&mut heap, &mut mem, &mut dos, ap).expect("leave work/");
        assert_ne!(flags(&mem, ap) & APF_DIDDIR, 0);
        assert_ne!(
            flags(&mem, ap) & APF_DIR_CHANGED,
            0,
            "leaving a directory should also set DirChanged"
        );
    }

    #[test]
    fn non_wildcard_directory_match_can_still_be_descended_into() {
        // Real `List DIR:` (a bare, non-wildcard directory argument)
        // still lists DIR:'s contents -- confirmed against the real
        // Workbench 3.1.4 List binary, which locks the directory
        // directly via MatchFirst, then sets APF_DODIR itself before
        // the next MatchNext.
        let tmp = TempDir::new("nonwild-descend");
        fs::create_dir(tmp.path().join("work")).unwrap();
        fs::write(tmp.path().join("work/a.txt"), b"a").unwrap();
        let (mut heap, mut mem, mut dos) = setup(tmp.path());
        let ap = alloc_ap(&mut heap, &mut mem, 0);

        match_first(&mut heap, &mut mem, &mut dos, b"SYS:work", ap).expect("match");
        assert_eq!(fib_name(&mem, ap), b"work");
        assert_eq!(flags(&mem, ap) & APF_ITSWILD, 0, "no wildcard was used");

        set_flag_bit(&mut mem, ap, APF_DODIR, true);
        match_next(&mut heap, &mut mem, &mut dos, ap).expect("descend into work/");
        assert_eq!(
            fib_name(&mem, ap),
            b"a.txt",
            "should now list work/'s contents"
        );

        // work/ has only one entry, so the next call pops back out,
        // restoring ap_Info to "work" itself and signaling DIDDIR --
        // same cascade as the wildcard recursive-descent case.
        match_next(&mut heap, &mut mem, &mut dos, ap).expect("leave work/");
        assert_ne!(flags(&mem, ap) & APF_DIDDIR, 0);
        assert_eq!(fib_name(&mem, ap), b"work");

        set_flag_bit(&mut mem, ap, APF_DIDDIR, false);
        let err = match_next(&mut heap, &mut mem, &mut dos, ap).unwrap_err();
        assert_eq!(err, ERROR_NO_MORE_ENTRIES);

        match_end(&mut heap, &mut mem, &mut dos, ap);
        assert!(dos.locks.is_empty());
    }

    #[test]
    fn recursive_dodir_descent_reapplies_pattern_and_signals_diddir() {
        let tmp = TempDir::new("recursive");
        fs::create_dir_all(tmp.path().join("root/sub")).unwrap();
        fs::write(tmp.path().join("root/top.txt"), b"top").unwrap();
        fs::write(tmp.path().join("root/sub/inner.txt"), b"inner").unwrap();
        let (mut heap, mut mem, mut dos) = setup(tmp.path());
        let ap = alloc_ap(&mut heap, &mut mem, 0);

        // "sub" < "top.txt" byte-wise, so the directory comes first.
        match_first(&mut heap, &mut mem, &mut dos, b"SYS:root/#?", ap).expect("match");
        assert_eq!(fib_name(&mem, ap), b"sub");

        // Ask to descend into it.
        set_flag_bit(&mut mem, ap, APF_DODIR, true);
        match_next(&mut heap, &mut mem, &mut dos, ap).expect("descend");
        assert_eq!(fib_name(&mem, ap), b"inner.txt", "should scan inside sub/");
        assert_eq!(
            flags(&mem, ap) & APF_DODIR,
            0,
            "APF_DODIR is cleared on entry"
        );

        // sub/ has only one matching entry, so the next call pops back
        // out, restoring ap_Info to "sub" itself and signaling DIDDIR.
        match_next(&mut heap, &mut mem, &mut dos, ap).expect("leave sub");
        assert_ne!(flags(&mem, ap) & APF_DIDDIR, 0);
        assert_eq!(fib_name(&mem, ap), b"sub", "ap_Info shows the exited dir");

        // Caller clears APF_DIDDIR and continues; next entry is top.txt.
        set_flag_bit(&mut mem, ap, APF_DIDDIR, false);
        match_next(&mut heap, &mut mem, &mut dos, ap).expect("top.txt");
        assert_eq!(fib_name(&mem, ap), b"top.txt");

        let err = match_next(&mut heap, &mut mem, &mut dos, ap).unwrap_err();
        assert_eq!(err, ERROR_NO_MORE_ENTRIES);

        match_end(&mut heap, &mut mem, &mut dos, ap);
        assert!(dos.locks.is_empty(), "MatchEnd should unlock every level");
    }

    // --- End-to-end: real A-line trap dispatch ---

    use crate::backend::{M68kCpu, TRAP_TABLE_END};
    use crate::dispatch::{Runtime, StartConfig};
    use crate::guestmem::write_c_string;

    fn move_imm_to_d(n: u16) -> u16 {
        0x203C | (n << 9)
    }
    fn jsr_disp16(an: u16) -> u16 {
        0x4EA8 | an
    }
    const RTS: u16 = 0x4E75;

    fn push_move_imm_to_d(words: &mut Vec<u16>, dn: u16, imm: u32) -> usize {
        let idx = words.len();
        words.push(move_imm_to_d(dn));
        words.push((imm >> 16) as u16);
        words.push(imm as u16);
        idx
    }
    fn push_jsr(words: &mut Vec<u16>, an: u16, disp: i32) {
        words.push(jsr_disp16(an));
        words.push(disp as u16);
    }
    fn patch_imm32(words: &mut [u16], idx: usize, value: u32) {
        words[idx + 1] = (value >> 16) as u16;
        words[idx + 2] = value as u16;
    }
    fn load_words(mem: &mut FlatMemory, addr: u32, words: &[u16]) {
        let mut offset = addr;
        for &w in words {
            mem.write_u16(offset, w);
            offset += 2;
        }
    }

    #[test]
    fn end_to_end_match_first_via_trap_dispatch() {
        let tmp = TempDir::new("e2e");
        fs::write(tmp.path().join("hello.txt"), b"hi").unwrap();

        // D1 = pattern, D2 = AnchorPath*; jsr MatchFirst(a6); D0 (== the
        // exit code) should be 0 (success).
        let mut words = Vec::new();
        let pat_idx = push_move_imm_to_d(&mut words, 1, 0);
        let ap_idx = push_move_imm_to_d(&mut words, 2, 0);
        push_jsr(&mut words, 6, -822); // MatchFirst(a6)
        words.push(RTS);

        let pat = b"SYS:hello.txt";
        let pat_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        let ap_addr = (pat_addr + pat.len() as u32 + 1 + 3) & !3;
        patch_imm32(&mut words, pat_idx, pat_addr);
        patch_imm32(&mut words, ap_idx, ap_addr);

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, TRAP_TABLE_END, &words);
        write_c_string(&mut mem, pat_addr, pat);
        for i in 0..AP_BUF_OFFSET {
            mem.write_u8(ap_addr + i, 0);
        }

        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry: TRAP_TABLE_END,
                load_end: ap_addr + AP_BUF_OFFSET,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        rt.set_vfs(vfs_over(tmp.path()));
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, 0, "MatchFirst should report success");
        assert_eq!(
            read_c_string(rt.memory(), ap_addr + AP_INFO_OFFSET + 8),
            b"hello.txt"
        );
    }

    #[test]
    fn end_to_end_match_next_exhaustion_also_sets_io_err() {
        // Real MatchFirst/MatchNext leave the same code in IoErr() on
        // failure, not just D0 -- found missing while running the real
        // Sort command (Workbench 3.1.4 C:), which checks
        // IoErr() != ERROR_NO_MORE_ENTRIES after a failing MatchNext
        // rather than comparing D0 directly, a real, common AmigaDOS
        // idiom. MatchFirst(non-wildcard file) then MatchNext (which
        // exhausts immediately -- see match_first's non-wildcard
        // branch) then IoErr(a6) should report ERROR_NO_MORE_ENTRIES.
        let tmp = TempDir::new("e2e-ioerr");
        fs::write(tmp.path().join("hello.txt"), b"hi").unwrap();

        let mut words = Vec::new();
        let pat_idx = push_move_imm_to_d(&mut words, 1, 0);
        let ap_idx = push_move_imm_to_d(&mut words, 2, 0);
        push_jsr(&mut words, 6, -822); // MatchFirst(a6)
        let ap_idx2 = push_move_imm_to_d(&mut words, 1, 0);
        push_jsr(&mut words, 6, -828); // MatchNext(a6) -- D1 = AnchorPath*
        push_jsr(&mut words, 6, -132); // IoErr(a6) -- D0 = the exit code
        words.push(RTS);

        let pat = b"SYS:hello.txt";
        let pat_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        let ap_addr = (pat_addr + pat.len() as u32 + 1 + 3) & !3;
        patch_imm32(&mut words, pat_idx, pat_addr);
        patch_imm32(&mut words, ap_idx, ap_addr);
        patch_imm32(&mut words, ap_idx2, ap_addr);

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, TRAP_TABLE_END, &words);
        write_c_string(&mut mem, pat_addr, pat);
        for i in 0..AP_BUF_OFFSET {
            mem.write_u8(ap_addr + i, 0);
        }

        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry: TRAP_TABLE_END,
                load_end: ap_addr + AP_BUF_OFFSET,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        rt.set_vfs(vfs_over(tmp.path()));
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(
            code, ERROR_NO_MORE_ENTRIES,
            "IoErr() should report the same code MatchNext returned in D0"
        );
    }

    #[test]
    fn match_end_frees_the_achains_and_a_buffer_overflow_leaks_nothing_362() {
        let tmp = TempDir::new("achain-free");
        fs::write(tmp.path().join("a.txt"), b"x").unwrap();
        fs::create_dir(tmp.path().join("sub")).unwrap();
        fs::write(tmp.path().join("sub").join("b.txt"), b"x").unwrap();
        let (mut heap, mut mem, mut dos) = setup(tmp.path());

        // A normal walk: every AChain it allocated is gone after MatchEnd.
        let ap = alloc_ap(&mut heap, &mut mem, 64);
        match_first(&mut heap, &mut mem, &mut dos, b"SYS:#?", ap).expect("match");
        let base = mem.read_u32(ap + AP_BASE_OFFSET);
        assert!(
            heap.size_of_live_alloc(base).is_some(),
            "live during the walk"
        );
        match_end(&mut heap, &mut mem, &mut dos, ap);
        assert!(heap.size_of_live_alloc(base).is_none(), "freed by MatchEnd");
        assert_eq!(mem.read_u32(ap + AP_BASE_OFFSET), 0, "no stale ap_Base");
        assert_eq!(mem.read_u32(ap + AP_LAST_OFFSET), 0, "no stale ap_Last");
        assert!(dos.locks.is_empty());

        // MatchFirst failing with ERROR_BUFFER_OVERFLOW stores no scan
        // state, so MatchEnd could never free what it had allocated:
        // it must clean up itself.
        let live_before = heap.size_of_live_alloc(ap);
        let small = alloc_ap(&mut heap, &mut mem, 4);
        let err = match_first(&mut heap, &mut mem, &mut dos, b"SYS:a.txt", small).unwrap_err();
        assert_eq!(err, ERROR_BUFFER_OVERFLOW);
        assert!(dos.locks.is_empty(), "the lock was released");
        assert!(dos.anchor_states.is_empty());
        assert_eq!(heap.size_of_live_alloc(ap), live_before);
    }
}
