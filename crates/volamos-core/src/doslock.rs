//! `dos.library` locks (`Lock`/`UnLock`/`DupLock`/`ParentDir`/
//! `CurrentDir`) and directory traversal (`Examine`/`ExNext`).
//!
//! # Lock model
//!
//! A lock is, on the guest side, a 20-byte `struct FileLock` allocated on
//! the guest heap (real AmigaOS layout: `fl_Link` `BPTR` at offset 0,
//! `fl_Key` `LONG` at offset 4, `fl_Access` `LONG` at offset 8, `fl_Task`
//! at offset 12, `fl_Volume` at offset 16). `Lock()` writes the
//! requested access mode into `fl_Access` and a debug id into `fl_Key`,
//! purely so a guest- or host-side debugger inspecting the struct sees
//! something meaningful there -- exactly [`crate::dosfile`]'s
//! `FileHandle`/`fh_Arg1` pattern, reused verbatim. `fl_Volume` is still
//! always zeroed -- nothing in this runtime inspects it, and there's no
//! real multi-volume `DosList` entry it could meaningfully point at
//! (see `crate::dosdevlist`'s module docs). `fl_Task`, however, is
//! *not* zeroed (issue #186, a reversal of this module's original
//! choice): every lock's `fl_Task` points at the same synthetic
//! filesystem handler `MsgPort` a `FileHandle`'s `fh_Type` does
//! ([`crate::dosfile::DosState::fs_port_addr`]), because a real
//! `ixemul.library`-linked program's `__plock()` sends a raw
//! `ACTION_LOCATE_OBJECT` packet straight to a lock's own `fl_Task` to
//! resolve the next path component -- exactly the real, documented
//! AmigaOS idiom (the RKRM's own `Lock()` implementation notes say
//! `fl_Task` "shall point to a `MsgPort` through which the maintaining
//! file system can be contacted"). [`DosState::new_lock`] is the single
//! site every lock-creation call (`Lock`, `ParentDir`, `DupLock`,
//! `CurrentDir`'s restore, `CreateDir`, `GetDeviceProc`'s internal
//! lock, etc. -- they all funnel through it) goes through, so there's
//! no second place that still zeroes it and needs separate auditing.
//!
//! The struct's guest *address* keys a host-side registry entry
//! ([`LockEntry`], in [`crate::dosfile::DosState::locks`]) holding the
//! resolved host path, the *normalized Amiga path* that reached it (see
//! below), and the requested access mode. `Lock` succeeds regardless of
//! what other locks exist on the same object; the access mode is recorded
//! for debuggability only.
//!
//! A file open with an exclusive lock is the exception: the calls that take
//! its name (`Lock`, `Open`, `DeleteFile`, `Rename`, `SetProtection`,
//! `SetComment` and `SetFileDate`) and `DupLockFromFH` fail on it with
//! `ERROR_OBJECT_IN_USE`. This matches FFS on Kickstart 3.1 (tested under
//! Copperline), but not `RAM:`, where `Rename` and the `Set` calls succeed.
//! `MODE_NEWFILE` opens a file that way (NDK 3.2 `dos/dos.h`), so a C
//! library that checks for a file by locking it does not find one it is
//! still writing.
//! `ChangeMode` can make a handle's lock shared or exclusive. This covers
//! host volumes only, not ones on a disk image ([`crate::dosdev`]).
//!
//! # `CurrentDir` and Amiga-path reconstruction
//!
//! A lock's host path alone can't drive `CurrentDir`: [`crate::vfs::Vfs`]'s
//! current directory is an *Amiga* path string, and a host [`std::path::
//! PathBuf`] can't be turned back into one in general (assigns and
//! auto-assign mean several Amiga paths -- or none -- can map to the same
//! host directory). So every lock also remembers the normalized Amiga
//! path that produced it, via [`crate::vfs::Vfs::resolve_with_amiga_path`]
//! (a small T11 addition to `vfs.rs`: it's [`crate::vfs::Vfs::resolve`]
//! plus reconstructing `leading_name:comp/comp/...` from the same
//! component-matching walk, so the case matches what's actually on disk).
//!
//! `CurrentDir(lock)` looks up `lock`'s `amiga_path`, calls
//! [`crate::vfs::Vfs::set_cwd`] with it, and returns the *previous*
//! current-dir lock's `BPTR` (`0` if the process was still on its
//! initial, no-lock, current directory). `CurrentDir(0)` restores that
//! initial current directory: [`crate::dosfile::DosState::initial_cwd`]
//! caches `Vfs::cwd()` the first time any `CurrentDir` call runs (before
//! it's ever changed), specifically so `0` has something to restore to.
//!
//! # `ParentDir` and the volume-root clamp
//!
//! `ParentDir` pops the last component off a lock's normalized Amiga
//! path and re-resolves. When there's no component left to pop (the lock
//! is already a volume root), real `ParentDir` returns `0` in `D0` *with
//! `IoErr()` left at `0`* -- not an error, just "no parent" -- and this
//! implementation matches that rather than setting an error code.
//!
//! # `Examine`/`ExNext`
//!
//! `Examine` fills a guest `struct FileInfoBlock` (`fib`, 260 bytes,
//! allocated by the *guest program*, not by us -- see [`fill_fib`] for
//! the exact offsets) from a lock's own target (file or directory; for a
//! directory this includes a volume root, whose `fib_FileName` is the
//! volume name). If the lock is a directory, `Examine` also
//! (re)initializes ExNext iterator state for it: a `Vec` of the
//! directory's entry names, sorted byte-wise for deterministic (parity-
//! run-stable) enumeration order, plus a cursor -- exactly the real
//! "`Examine` then repeated `ExNext` until failure" protocol. `ExNext`
//! advances that cursor, filling `fib` from each entry in turn; when
//! exhausted it returns `DOSFALSE` with `IoErr()` =
//! [`ERROR_NO_MORE_ENTRIES`]. `Examine`/`ExNext` on a *file* lock: `Examine`
//! still fills `fib` (from the file itself), but `ExNext` fails with
//! [`crate::dosfile::ERROR_OBJECT_WRONG_TYPE`] -- there's nothing to
//! enumerate.
//!
//! `fib_Date`/`fib_Protection`/`fib_Comment` come from the target's
//! `.uaem` sidecar file if one exists (see [`crate::dosmeta`]).
//! Without one, `fib_Protection` is `0` and the comment empty, and
//! `fib_Date` is **the host file's modification time**, in the host's
//! local time (see [`crate::dosdate::datestamp_for_host_path`]).
//!
//! That date used to be a fixed AmigaOS epoch for every file, on the
//! reasoning that a live mtime is a source of non-determinism ahead of
//! Phase 4's time-freezing parity harness. Issue #287 retired that
//! trade: it made every file equally ancient, so `make`, `List
//! SINCE`/`UPTO` and a libc `stat()` -- even on a file the guest had
//! just written and closed -- could not tell any two files apart. It
//! was also an unnoticed divergence from the parity oracle, which has
//! always reported the real mtime (`os.path.getmtime` in amitools'
//! `vamos/lib/dos/Lock.py`); no fixture printed a date, so no harness
//! run ever compared one. Determinism where it is actually needed
//! comes from a checked-in sidecar, whose date still outranks the
//! host's.
//!
//! # `MakeLink`/`ReadLink` (issue #160)
//!
//! Real AmigaOS "soft link" semantics map naturally onto a host
//! symlink, and "hard link" onto a host hard link -- see
//! [`DosState::make_link_hard`]/[`DosState::make_link_soft`]'s docs for
//! the details and the Windows-specific judgment call. This runtime
//! does **not** implement the real "filesystem returns
//! `ERROR_IS_SOFT_LINK`, DOS calls `ReadLink`, retries" protocol inside
//! `Lock`/`Open`/`Examine` -- deliberately out of scope: a host symlink
//! already transparently resolves via ordinary host filesystem calls
//! (`std::fs::metadata` et al follow it), so those calls "just work" on
//! a soft link without any extra code here. `MakeLink`/`ReadLink`
//! themselves are implemented for a guest that calls them directly.
//!
//! A further judgment call, deliberately **not** implemented: whether
//! `Examine`/`ExNext`/`ExAll` should report `ST_SOFTLINK` (3) for a
//! host symlink entry instead of the type it resolves to. [`fill_fib`]
//! (and [`crate::dosexall`]'s equivalent scan) use `std::fs::metadata`,
//! which follows symlinks, so a soft link currently lists as whatever
//! it points at (or fails to list at all if it's dangling). Detecting
//! this would need `std::fs::symlink_metadata` plus a
//! `file_type().is_symlink()` check at every `fill_fib` call site; cut
//! for scope here rather than touching that shared, already-tested
//! machinery -- see issue #160's closing PR for the explicit "deferred"
//! callout.

use std::path::{Path, PathBuf};

use crate::cpu::{Cpu, DataRegister};
use crate::dispatch::{DOS_LIBRARY_BASE, DispatchError, HandlerContext, LibraryTable};
use crate::dosfile::{
    DosState, ERROR_INVALID_LOCK, ERROR_OBJECT_IN_USE, ERROR_OBJECT_WRONG_TYPE, HostHandle,
    map_io_error, map_vfs_error,
};
use crate::dosmeta;
use crate::guestmem::{GuestHeap, addr_from_bptr, bptr_from_addr, read_c_string, write_c_string};
use crate::lvos::dos::DOS_LVOS;
use crate::memory::AddressSpace;
use crate::vfs::ResolveMode;

// --- AmigaOS constants this module owns ---

/// `Lock`'s `accessMode` argument: shared access (the common case; most
/// callers use this).
pub const SHARED_LOCK: i32 = -2;
/// `Lock`'s `accessMode` argument: exclusive access.
pub const EXCLUSIVE_LOCK: i32 = -1;

/// `SameLock`'s return codes (`dos/dos.h`).
pub const LOCK_DIFFERENT: i32 = -1;
pub const LOCK_SAME: i32 = 0;
pub const LOCK_SAME_VOLUME: i32 = 1;
/// Alias for [`SHARED_LOCK`] used by some callers/headers.
pub const ACCESS_READ: i32 = SHARED_LOCK;
/// Alias for [`EXCLUSIVE_LOCK`] used by some callers/headers.
pub const ACCESS_WRITE: i32 = EXCLUSIVE_LOCK;

/// `ExNext`'s "no more entries" `IoErr()` code.
pub const ERROR_NO_MORE_ENTRIES: i32 = 232;

/// `ChangeMode`'s `type` argument: `object` is a lock (`<dos/dos.h>`).
pub const CHANGE_LOCK: i32 = 0;
/// `ChangeMode`'s `type` argument: `object` is a filehandle
/// (`<dos/dos.h>`).
pub const CHANGE_FH: i32 = 1;

/// `Close`/boolean-success convention: AmigaOS `BOOL` true is `-1`.
const DOSTRUE: u32 = 0xFFFF_FFFF;
/// `Close`/boolean-failure convention.
const DOSFALSE: u32 = 0;

/// `sizeof(struct FileLock)`: 20 bytes (`fl_Link`, `fl_Key`, `fl_Access`,
/// `fl_Task`, `fl_Volume`, each a 4-byte field). See the module docs'
/// "Lock model" section.
const FILE_LOCK_SIZE: u32 = 20;
/// Byte offset of `fl_Key` within `struct FileLock`.
const FL_KEY_OFFSET: u32 = 4;
/// Byte offset of `fl_Access` within `struct FileLock`.
const FL_ACCESS_OFFSET: u32 = 8;
/// Byte offset of `fl_Task` within `struct FileLock` -- see
/// [`DosState::new_lock`]'s doc for why this is now populated (issue
/// #186) rather than always zeroed.
const FL_TASK_OFFSET: u32 = 12;

/// `sizeof(struct FileInfoBlock)`: 260 bytes. Allocated by the *guest
/// program*, never by this runtime -- see [`fill_fib`].
pub(crate) const FIB_SIZE: u32 = 260;
const FIB_DISKKEY_OFFSET: u32 = 0;
const FIB_DIRENTRYTYPE_OFFSET: u32 = 4;
const FIB_FILENAME_OFFSET: u32 = 8;
/// `fib_FileName` is a `NUL`-terminated `TEXT[108]` (NDK `dos/dos.h`) --
/// 107 usable characters plus the terminator.
pub(crate) const FIB_FILENAME_MAX_CHARS: usize = 107;
const FIB_PROTECTION_OFFSET: u32 = 116;
const FIB_ENTRYTYPE_OFFSET: u32 = 120;
const FIB_SIZE_OFFSET: u32 = 124;
const FIB_NUMBLOCKS_OFFSET: u32 = 128;
const FIB_DATE_OFFSET: u32 = 132;
const FIB_COMMENT_OFFSET: u32 = 144;
/// `fib_OwnerUID` and, in the low word, `fib_OwnerGID`.
const FIB_OWNER_OFFSET: u32 = 224;

/// `fib_DirEntryType`/`fib_EntryType` for a directory (positive; the
/// exact positive value is only ever compared `> 0` by real callers, `2`
/// matches what real AmigaOS filesystems commonly report for a
/// subdirectory). Also `ed_Type` in [`crate::dosexall`]'s `ExAllData`
/// entries.
pub(crate) const ENTRY_TYPE_DIR: i32 = 2;
/// `fib_DirEntryType`/`fib_EntryType` for a plain file.
pub(crate) const ENTRY_TYPE_FILE: i32 = -3;

/// Bytes per block used to compute `fib_NumBlocks` from a file's size
/// (`ceil(size / BLOCK_SIZE)`); AmigaOS filesystems commonly use 512-byte
/// blocks, and nothing about this runtime depends on it matching a real
/// filesystem's actual block size -- it's cosmetic.
const BLOCK_SIZE: u32 = 512;

/// One `Lock`'s host-side registry entry.
#[derive(Debug, Clone)]
pub struct LockEntry {
    /// The resolved host path.
    pub host_path: PathBuf,
    /// The normalized Amiga path that reached it (see the module docs'
    /// "`CurrentDir` and Amiga-path reconstruction" section).
    pub amiga_path: String,
    /// The access mode requested at `Lock` time ([`SHARED_LOCK`] or
    /// [`EXCLUSIVE_LOCK`]). Another lock on the object is not refused for
    /// it, but `OpenFromLock` makes the handle of an exclusive one
    /// exclusive (see [`DosState::open_from_lock`]).
    pub access: i32,
}

/// Per-lock `ExNext` iterator state, created by `Examine` on a directory
/// lock.
#[derive(Debug, Clone)]
pub struct ExNextState {
    /// Directory entries, sorted byte-wise by name for deterministic
    /// enumeration order, each with the host path its data comes from.
    entries: Vec<(String, PathBuf)>,
    /// Index of the next entry `ExNext` will return.
    next_index: usize,
}

impl DosState {
    /// Allocates a fresh `struct FileLock` on the guest heap for
    /// `(host_path, amiga_path)` at `access`, registers it in
    /// `self.locks`, and returns its `BPTR`.
    pub(crate) fn new_lock(
        &mut self,
        heap: &mut GuestHeap,
        mem: &mut dyn AddressSpace,
        host_path: PathBuf,
        amiga_path: String,
        access: i32,
    ) -> Result<u32, i32> {
        self.next_lock_id = self.next_lock_id.wrapping_add(1);
        let key = self.next_lock_id;
        let addr = alloc_lock_struct(heap, mem, key, access)
            .map_err(|_| crate::dosfile::ERROR_NO_FREE_STORE)?;
        // `fl_Task` (issue #186): every lock now points at the same
        // synthetic filesystem handler port a `FileHandle`'s `fh_Type`
        // does ([`crate::dosfile::DosState::fs_port_addr`]), so a
        // program that sends a raw `DosPacket` to `lock->fl_Task` (e.g.
        // `ixemul.library`'s `__plock()`, which locates objects with
        // `ACTION_LOCATE_OBJECT` sent straight to a lock's own task)
        // reaches [`crate::dospkt::handle_fs_packet`] exactly like a
        // `fh_Type`-addressed send already does -- see this module's
        // former "always zeroed here" doc, now obsolete now that
        // something in this runtime *does* inspect `fl_Task`. This is
        // safe for every existing lock-creation site: they all funnel
        // through this one function, there's no second, bypassing path
        // that creates a `FileLock` directly, and `fl_Task` being a
        // real, PutMsg-interceptable port rather than `0` changes
        // nothing observable for a guest that (like every other caller
        // so far) never sends it packets at all.
        let fl_task = match self.fs_port_addr(heap, mem) {
            Ok(fl_task) => fl_task,
            Err(e) => {
                let _ = heap.free(addr);
                return Err(e);
            }
        };
        mem.write_u32(addr.wrapping_add(FL_TASK_OFFSET), fl_task);
        self.released_lock_paths.remove(&addr);
        self.locks.insert(
            addr,
            LockEntry {
                host_path,
                amiga_path,
                access,
            },
        );
        Ok(bptr_from_addr(addr))
    }

    /// `Lock(name, access_mode)`: resolves `name` (must already exist --
    /// works on files and directories alike) and creates a lock on it.
    pub fn lock(
        &mut self,
        heap: &mut GuestHeap,
        mem: &mut dyn AddressSpace,
        name: &str,
        access_mode: i32,
    ) -> Result<u32, i32> {
        if let Some(locked) = self.dev_lock(heap, mem, name, access_mode) {
            return locked;
        }
        let vfs = self
            .vfs
            .as_ref()
            .ok_or(crate::dosfile::ERROR_OBJECT_NOT_FOUND)?;
        let resolved = vfs
            .resolve_with_amiga_path(name, ResolveMode::MustExist)
            .map_err(|e| map_vfs_error(&e))?;
        self.check_not_in_use(&resolved.host_path)?;
        self.new_lock(
            heap,
            mem,
            resolved.host_path,
            resolved.amiga_path,
            access_mode,
        )
    }

    /// Whether `host_path` keeps `.uaem` metadata sidecars
    /// ([`crate::vfs::Vfs::sidecars_enabled`]); yes without a [`crate::vfs::Vfs`].
    pub(crate) fn sidecars_on(&self, host_path: &Path) -> bool {
        self.vfs
            .as_ref()
            .is_none_or(|vfs| vfs.sidecars_enabled(host_path))
    }

    /// Fails with [`ERROR_OBJECT_IN_USE`] if the file at `host_path` is open
    /// with an exclusive lock.
    pub(crate) fn check_not_in_use(&self, host_path: &Path) -> Result<(), i32> {
        let in_use = self.handles.values().any(|handle| {
            matches!(handle,
                     HostHandle::HostFile { host_path: path, exclusive: true, .. }
                         if path == host_path)
        });
        if in_use {
            Err(ERROR_OBJECT_IN_USE)
        } else {
            Ok(())
        }
    }

    /// The packet-level `Lock`: `ACTION_LOCATE_OBJECT` (RKRM
    /// `packet-documentation.md`). Like [`Self::lock`], but resolves
    /// `name` relative to an existing lock (`parent_lock_addr`, `0` for
    /// "relative to the root of the currently inserted volume") instead
    /// of the process's current directory -- via
    /// [`crate::dosfile::DosState::combine_lock_path`], the same helper
    /// [`crate::dosfile::DosState::open_into_handle`] uses for the
    /// matching `ACTION_FINDINPUT`/`ACTION_FINDOUTPUT`/`ACTION_FINDUPDATE`
    /// packets. `mode` is `dp_Arg3` verbatim ([`SHARED_LOCK`] or
    /// [`EXCLUSIVE_LOCK`] -- the RKRM notes some callers pass garbage
    /// here and file systems should treat it as `SHARED_LOCK`, but this
    /// just stores whatever's given, same as [`Self::lock`] already
    /// does for the library-call path).
    pub fn locate_object(
        &mut self,
        heap: &mut GuestHeap,
        mem: &mut dyn AddressSpace,
        parent_lock_addr: u32,
        name: &str,
        mode: i32,
    ) -> Result<u32, i32> {
        let combined = self.combine_lock_path(parent_lock_addr, name)?;
        self.lock(heap, mem, &combined, mode)
    }

    /// `CreateDir(name)`: creates a new, empty directory -- its parent
    /// must already exist; this doesn't create intermediate directories
    /// -- and returns an [`EXCLUSIVE_LOCK`] on it. Fails with
    /// [`crate::dosfile::ERROR_OBJECT_EXISTS`] if a file or directory of
    /// that name already exists.
    pub fn create_dir(
        &mut self,
        heap: &mut GuestHeap,
        mem: &mut dyn AddressSpace,
        name: &str,
    ) -> Result<u32, i32> {
        if let Some(made) = self.dev_create_dir(heap, mem, name) {
            return made;
        }
        let vfs = self
            .vfs
            .as_ref()
            .ok_or(crate::dosfile::ERROR_OBJECT_NOT_FOUND)?;
        let resolved = vfs
            .resolve_with_amiga_path(name, ResolveMode::ParentMustExist)
            .map_err(|e| map_vfs_error(&e))?;
        if resolved.host_path.exists() {
            return Err(crate::dosfile::ERROR_OBJECT_EXISTS);
        }
        vfs.check_writable(&resolved.host_path)
            .map_err(|e| map_vfs_error(&e))?;
        std::fs::create_dir(&resolved.host_path).map_err(|e| map_io_error(&e))?;
        self.new_lock(
            heap,
            mem,
            resolved.host_path,
            resolved.amiga_path,
            EXCLUSIVE_LOCK,
        )
    }

    /// `DeleteFile(name)`: removes a file, empty directory, or link.
    /// Fails with [`crate::dosfile::ERROR_DIRECTORY_NOT_EMPTY`] for a
    /// non-empty directory, and with [`ERROR_OBJECT_IN_USE`] for a file open
    /// with an exclusive lock. This runtime never marks anything
    /// delete-protected (`fill_fib` always reports `fib_Protection ==
    /// 0`), so unlike real `DeleteFile` there's no
    /// `ERROR_DELETE_PROTECTED` case here. Also removes the target's own
    /// `.uaem` sidecar ([`crate::dosmeta`]), if it has one -- best-effort
    /// (a sidecar removal failure doesn't fail the whole call, since the
    /// primary object is already gone by that point), so a deleted
    /// object doesn't leave an orphaned metadata file behind.
    pub fn delete_file(&mut self, name: &str) -> Result<(), i32> {
        if let Some(done) = self.dev_delete(name) {
            return done;
        }
        let vfs = self
            .vfs
            .as_ref()
            .ok_or(crate::dosfile::ERROR_OBJECT_NOT_FOUND)?;
        let host_path = vfs
            .resolve(name, ResolveMode::MustExist)
            .map_err(|e| map_vfs_error(&e))?;
        if vfs.is_volume_root(&host_path) {
            return Err(ERROR_OBJECT_WRONG_TYPE);
        }
        self.check_not_in_use(&host_path)?;
        vfs.check_writable(&host_path)
            .map_err(|e| map_vfs_error(&e))?;
        // symlink_metadata: deleting a soft link removes the link itself.
        // `metadata` followed it, so a link to a directory took the
        // `remove_dir` path and a dangling link reported NotFound.
        let meta = std::fs::symlink_metadata(&host_path).map_err(|e| map_io_error(&e))?;
        if meta.is_dir() {
            if std::fs::read_dir(&host_path)
                .map_err(|e| map_io_error(&e))?
                .next()
                .is_some()
            {
                return Err(crate::dosfile::ERROR_DIRECTORY_NOT_EMPTY);
            }
            std::fs::remove_dir(&host_path).map_err(|e| map_io_error(&e))?;
        } else {
            // A Windows directory symlink needs `remove_dir`, not `remove_file`.
            std::fs::remove_file(&host_path)
                .or_else(|e| {
                    if meta.file_type().is_symlink() {
                        std::fs::remove_dir(&host_path)
                    } else {
                        Err(e)
                    }
                })
                .map_err(|e| map_io_error(&e))?;
        }
        if self.sidecars_on(&host_path) {
            let _ = std::fs::remove_file(dosmeta::sidecar_path(&host_path));
        }
        Ok(())
    }

    /// `Rename(old_name, new_name)`: renames and/or relocates a file
    /// system object. Fails with [`crate::dosfile::ERROR_OBJECT_EXISTS`]
    /// if `new_name` already exists, and with [`ERROR_OBJECT_IN_USE`] if
    /// `old_name` is open with an exclusive lock. This runtime doesn't check that
    /// both paths are on the same volume/device (real `Rename` requires
    /// this; a cross-volume rename here just becomes a host
    /// `std::fs::rename`, which on most platforms fails on its own with
    /// an `IoErr()`-mappable error if the underlying filesystems truly
    /// differ) or reject relocating a directory into itself. Also
    /// relocates the object's own `.uaem` sidecar ([`crate::dosmeta`]),
    /// if it has one -- best-effort (a sidecar rename failure doesn't
    /// fail the whole call, since the primary rename already succeeded
    /// by that point), so a renamed object doesn't lose its recorded
    /// protection bits/comment or leave an orphaned metadata file under
    /// the old name.
    pub fn rename(&mut self, old_name: &str, new_name: &str) -> Result<(), i32> {
        if let Some(done) = self.dev_rename(old_name, new_name) {
            return done;
        }
        let vfs = self
            .vfs
            .as_ref()
            .ok_or(crate::dosfile::ERROR_OBJECT_NOT_FOUND)?;
        let old_path = vfs
            .resolve(old_name, ResolveMode::MustExist)
            .map_err(|e| map_vfs_error(&e))?;
        if vfs.is_volume_root(&old_path) {
            return Err(ERROR_OBJECT_WRONG_TYPE);
        }
        self.check_not_in_use(&old_path)?;
        let new_path = vfs
            .resolve(new_name, ResolveMode::ParentMustExist)
            .map_err(|e| map_vfs_error(&e))?;
        // `new_name` resolves case-insensitively, so renaming `foo` to `Foo`
        // finds `foo` itself: that is a case change of the same object (it
        // works on a real FFS), not an existing target. Rename it to the
        // spelling the guest typed.
        let new_path = if new_path == old_path {
            let typed = new_name
                .rsplit(['/', ':'])
                .find(|c| !c.is_empty())
                .filter(|c| crate::vfs::is_safe_component(c))
                .ok_or(crate::dosfile::ERROR_INVALID_COMPONENT_NAME)?;
            let renamed = old_path.with_file_name(typed);
            if renamed == old_path {
                // Onto its own exact name: the target exists, as before.
                return Err(crate::dosfile::ERROR_OBJECT_EXISTS);
            }
            renamed
        } else if new_path.exists() {
            return Err(crate::dosfile::ERROR_OBJECT_EXISTS);
        } else {
            new_path
        };
        // Nothing may be renamed onto a sidecar's name (a link moved there
        // would be one the runtime writes through).
        if new_path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(dosmeta::is_sidecar_name_any_case)
        {
            return Err(crate::dosfile::ERROR_INVALID_COMPONENT_NAME);
        }
        // Both ends: moving an object out of a read-only volume changes
        // it as much as moving one in, and moving a directory that holds
        // a read-only one would take it out from under its protection
        // (issue #455).
        vfs.check_movable(&old_path)
            .map_err(|e| map_vfs_error(&e))?;
        vfs.check_writable(&new_path)
            .map_err(|e| map_vfs_error(&e))?;
        std::fs::rename(&old_path, &new_path).map_err(|e| map_io_error(&e))?;
        // The sidecar goes with the file where both places keep them. Moved
        // to one that does not, it is removed (the metadata is dropped, as
        // there is nowhere to keep it, and a later file of the old name must
        // not inherit it); from one that does not, it is not this
        // volume's to touch.
        let old_sidecar = dosmeta::sidecar_path(&old_path);
        if vfs.sidecars_enabled(&old_path) && old_sidecar.exists() {
            if vfs.sidecars_enabled(&new_path) {
                let _ = std::fs::rename(old_sidecar, dosmeta::sidecar_path(&new_path));
            } else {
                let _ = std::fs::remove_file(old_sidecar);
            }
        }
        Ok(())
    }

    /// `SameLock(lock1, lock2)`: [`LOCK_SAME`]/[`LOCK_SAME_VOLUME`]/
    /// [`LOCK_DIFFERENT`]. Identical `BPTR`s (including two `ZERO`
    /// locks) are always [`LOCK_SAME`]; otherwise this compares the
    /// locks' resolved, canonicalized host paths for [`LOCK_SAME`], and
    /// falls back to comparing their Amiga volume names for
    /// [`LOCK_SAME_VOLUME`]. An unknown (already-freed, or never a
    /// lock) address that isn't `ZERO` -- or a `ZERO` lock compared
    /// against a non-`ZERO` one -- is [`LOCK_DIFFERENT`], matching the
    /// RKRM's own "does not identify the ZERO lock as identical with a
    /// lock on the root of the boot volume" caveat.
    pub fn same_lock(&self, addr1: u32, addr2: u32) -> i32 {
        if addr1 == addr2 {
            return LOCK_SAME;
        }
        if let Some(answer) = self.dev_same_lock(addr1, addr2) {
            return answer;
        }
        let (Some(e1), Some(e2)) = (self.locks.get(&addr1), self.locks.get(&addr2)) else {
            return LOCK_DIFFERENT;
        };
        let c1 = e1
            .host_path
            .canonicalize()
            .unwrap_or_else(|_| e1.host_path.clone());
        let c2 = e2
            .host_path
            .canonicalize()
            .unwrap_or_else(|_| e2.host_path.clone());
        if c1 == c2 {
            return LOCK_SAME;
        }
        let vol1 = e1.amiga_path.split(':').next().unwrap_or("");
        let vol2 = e2.amiga_path.split(':').next().unwrap_or("");
        if vol1.eq_ignore_ascii_case(vol2) {
            LOCK_SAME_VOLUME
        } else {
            LOCK_DIFFERENT
        }
    }

    /// `SameDevice(lock1, lock2)`: whether the two locks are on partitions of
    /// the same physical device "as far as Dos can determine" (NDK 3.2
    /// `dos.doc`; the V36 entry always answered 0). Dos asks the locks'
    /// handlers, which is the same question as "the same volume" here, so it
    /// is true exactly when [`Self::same_lock`] is not [`LOCK_DIFFERENT`]:
    /// two locks on one object (an identical address included, valid or not)
    /// or on one volume as named by the leading part of their Amiga paths.
    /// Two volumes on separate handlers are false, which is a permitted
    /// "cannot tell", and so are two locks on one host directory reached under
    /// different assign names (`C:x` against `SYS:y`). A `NULL` lock is not
    /// resolved to the current directory's volume: it is `LOCK_DIFFERENT` from
    /// any real lock, as for `SameLock`. Not measured on a real Kickstart: the
    /// autodoc is the only source for the answers.
    pub fn same_device(&self, addr1: u32, addr2: u32) -> bool {
        self.same_lock(addr1, addr2) != LOCK_DIFFERENT
    }

    /// `UnLock(lock)`: frees the guest struct, the registry entry, and
    /// any `ExNext` iterator state for it. `addr == 0` (i.e. `UnLock(0)`)
    /// is a legal no-op, matching real `UnLock(BPTR NULL)`. Unknown
    /// (already-freed, or never a lock) addresses are also a silent
    /// no-op -- real `UnLock` returns nothing (`void`), so there's no
    /// `IoErr()`-reporting convention to follow here either way.
    pub fn unlock(&mut self, heap: &mut GuestHeap, addr: u32) {
        if addr == 0 {
            return;
        }
        if self.dev_unlock(heap, addr) {
            return;
        }
        self.exnext.remove(&addr);
        if let Some(entry) = self.locks.remove(&addr) {
            let _ = heap.free(addr);
            self.released_lock_paths.insert(addr, entry.amiga_path);
        }
    }

    /// `DupLock(lock)`: a new [`SHARED_LOCK`] on the same path.
    /// `DupLock(0) == 0` (also a legal no-op / not-an-error case).
    /// Fails with [`ERROR_INVALID_LOCK`] if `addr` isn't a currently-open
    /// lock.
    pub fn dup_lock(
        &mut self,
        heap: &mut GuestHeap,
        mem: &mut dyn AddressSpace,
        addr: u32,
    ) -> Result<u32, i32> {
        if addr == 0 {
            return Ok(0);
        }
        if let Some(dup) = self.dev_dup_lock(heap, mem, addr) {
            return dup;
        }
        let entry = self.locks.get(&addr).ok_or(ERROR_INVALID_LOCK)?.clone();
        self.new_lock(heap, mem, entry.host_path, entry.amiga_path, SHARED_LOCK)
    }

    /// `DupLockFromFH(fh)`: a [`SHARED_LOCK`] on the object the open
    /// file at `fh` was opened from -- only works for a
    /// [`crate::dosfile::HostHandle::HostFile`]-backed handle;
    /// `Input()`/`Output()`/`NIL:` have no Amiga path to lock. Returns `0`
    /// for any other handle (real `DupLockFromFH`'s own "lock or `NULL` for
    /// failure" contract documents no distinct `IoErr()` code for this, so
    /// none is set, matching [`Self::parent_of_fh`] below), and `0` with
    /// [`ERROR_OBJECT_IN_USE`] for one whose own lock is exclusive.
    pub fn dup_lock_from_fh(
        &mut self,
        heap: &mut GuestHeap,
        mem: &mut dyn AddressSpace,
        fh_addr: u32,
    ) -> u32 {
        if let Some(lock) = self.dev_dup_lock_from_fh(heap, mem, fh_addr) {
            return lock;
        }
        let Some(HostHandle::HostFile {
            amiga_path,
            host_path,
            exclusive,
            ..
        }) = self.handles.get(&fh_addr)
        else {
            return 0;
        };
        if *exclusive {
            self.set_io_err(ERROR_OBJECT_IN_USE);
            return 0;
        }
        let (amiga_path, host_path) = (amiga_path.clone(), host_path.clone());
        self.new_lock(heap, mem, host_path, amiga_path, SHARED_LOCK)
            .unwrap_or(0)
    }

    /// `ParentOfFH(fh)`: a [`SHARED_LOCK`] on the parent directory of
    /// the open file at `fh` -- the same "pop the last Amiga-path
    /// component and re-resolve" logic [`Self::parent_dir`] uses for a
    /// lock, just sourced from a handle's own stored Amiga path instead
    /// (deliberately not factored into one shared helper: `parent_dir`
    /// treats a path with no `:` at all as [`crate::dosfile::
    /// ERROR_INVALID_COMPONENT_NAME`], a real error, while this is
    /// documented as returning a plain `0`/`NULL` for *any* failure --
    /// collapsing the two would quietly change `parent_dir`'s existing,
    /// tested error reporting for a case that can't actually happen on
    /// this runtime's own well-formed paths anyway). Returns `0` for an
    /// unknown or non-file-backed handle, or when the handle is already
    /// at a volume root (no parent -- not an error, matching
    /// `parent_dir`'s own convention, though with no `IoErr()` set
    /// either way here since real `ParentOfFH` documents no code for
    /// this case).
    pub fn parent_of_fh(
        &mut self,
        heap: &mut GuestHeap,
        mem: &mut dyn AddressSpace,
        fh_addr: u32,
    ) -> u32 {
        if let Some(parent) = self.dev_parent_of_fh(heap, mem, fh_addr) {
            return parent;
        }
        let Some(HostHandle::HostFile { amiga_path, .. }) = self.handles.get(&fh_addr) else {
            return 0;
        };
        let amiga_path = amiga_path.clone();
        let Some((vol, rest)) = amiga_path.split_once(':') else {
            return 0;
        };
        let mut comps: Vec<&str> = rest.split('/').filter(|c| !c.is_empty()).collect();
        if comps.is_empty() {
            return 0;
        }
        comps.pop();
        let parent_path = format!("{vol}:{}", comps.join("/"));

        let Some(vfs) = self.vfs.as_ref() else {
            return 0;
        };
        let Ok(resolved) = vfs.resolve_with_amiga_path(&parent_path, ResolveMode::MustExist) else {
            return 0;
        };
        self.new_lock(
            heap,
            mem,
            resolved.host_path,
            resolved.amiga_path,
            SHARED_LOCK,
        )
        .unwrap_or(0)
    }

    /// `ExamineFH(fh, fib)`: fills `fib` from the open file at `fh`,
    /// exactly like [`Self::examine`] does for a lock on the same file
    /// -- see [`crate::dosfile::HostHandle::HostFile`] for the host
    /// path every open file carries. Fails with [`ERROR_INVALID_LOCK`]
    /// for an unknown handle or one of the `Input()`/`Output()`/`NIL:`
    /// handles (none of which are Amiga path-backed objects), or a
    /// mapped [`std::io::Error`] if the host `metadata` call fails.
    pub fn examine_fh(
        &mut self,
        mem: &mut dyn AddressSpace,
        fh_addr: u32,
        fib_addr: u32,
    ) -> Result<(), i32> {
        if let Some(done) = self.dev_examine_fh(mem, fh_addr, fib_addr) {
            return done;
        }
        let (amiga_path, host_path) = match self.handles.get(&fh_addr) {
            Some(HostHandle::HostFile {
                amiga_path,
                host_path,
                ..
            }) => (amiga_path.clone(), host_path.clone()),
            _ => return Err(ERROR_INVALID_LOCK),
        };
        let display_name = own_display_name(&amiga_path);
        let meta = std::fs::metadata(&host_path).map_err(|e| map_io_error(&e))?;
        let is_dir = meta.is_dir();
        let size = if is_dir { 0 } else { fib_size(meta.len()) };
        fill_fib(
            mem,
            fib_addr,
            &display_name,
            is_dir,
            size,
            &host_path,
            self.sidecars_on(&host_path),
        );
        Ok(())
    }

    /// `GetCurrentDirName(buf, len)`'s underlying value: the current
    /// directory's own normalized Amiga path string
    /// ([`crate::vfs::Vfs::cwd`]). Fails with [`crate::dosfile::
    /// ERROR_OBJECT_WRONG_TYPE`] if no [`crate::vfs::Vfs`] is installed
    /// -- the closest match this runtime has to real
    /// `GetCurrentDirName`'s documented "no CLI structure" failure
    /// (every guest process here is conceptually a CLI; the real
    /// absence this runtime can actually have is no path-resolution
    /// state at all).
    pub fn current_dir_name(&self) -> Result<String, i32> {
        self.vfs
            .as_ref()
            .map(|vfs| vfs.cwd().to_string())
            .ok_or(crate::dosfile::ERROR_OBJECT_WRONG_TYPE)
    }

    /// `ChangeMode(type, object, newmode)`: attempts to change the
    /// access mode of a lock or filehandle (e.g. shared -> exclusive).
    /// It succeeds for any currently-open lock or filehandle (per
    /// `type`), which the real autodoc's own "the handler may well
    /// reject this request" already tells callers not to rely on
    /// unconditionally -- even a real filesystem doesn't guarantee this
    /// succeeds.
    ///
    /// For `CHANGE_LOCK`, `newmode` is also written into the
    /// [`LockEntry::access`] field, mirroring that field's own existing
    /// "recorded for debuggability only" convention (see
    /// [`LockEntry::access`]'s doc) -- not because anything in this
    /// runtime reads it back to change behavior, but because a lock
    /// whose `ChangeMode` silently no-oped would show stale, misleading
    /// data to a debugger inspecting it, which `access`'s whole purpose
    /// is to avoid. For `CHANGE_FH`, it decides whether `Lock` is denied
    /// on the file (see the module docs' "Lock model" section).
    ///
    /// Like FFS on Kickstart 3.1 (tested under Copperline), it accepts any
    /// `newmode`, and treats all but [`EXCLUSIVE_LOCK`] as shared.
    ///
    /// Returns `false` for an unknown lock/filehandle (per `type`) or an
    /// invalid `type` value -- real `ChangeMode`'s own warning is that
    /// passing the *wrong* type for `object` "may crash the system", a
    /// risk that doesn't apply here since this is a plain lookup rather
    /// than a real handler dereferencing the object by its assumed
    /// type.
    pub fn change_mode(&mut self, change_type: i32, object_addr: u32, newmode: i32) -> bool {
        match change_type {
            CHANGE_LOCK => match self.locks.get_mut(&object_addr) {
                Some(entry) => {
                    entry.access = newmode;
                    true
                }
                None => false,
            },
            CHANGE_FH => match self.handles.get_mut(&object_addr) {
                Some(HostHandle::HostFile { exclusive, .. }) => {
                    *exclusive = newmode == EXCLUSIVE_LOCK;
                    true
                }
                Some(_) => true,
                None => false,
            },
            _ => false,
        }
    }

    /// `MakeLink(name, dest, FALSE)`'s hard-link half: `dest` is a
    /// `BPTR` lock on an already-existing target, and this creates a
    /// real host hard link from `name` to that target via
    /// [`std::fs::hard_link`]. `name` is resolved
    /// [`ResolveMode::ParentMustExist`] (the link itself obviously
    /// doesn't exist yet -- same resolve mode [`Self::create_dir`]/
    /// [`Self::rename`]'s `new_name` use). Fails with
    /// [`crate::dosfile::ERROR_OBJECT_EXISTS`] if something's already
    /// there (matching [`Self::create_dir`]'s own existing convention
    /// for that), [`ERROR_INVALID_LOCK`] if `dest` isn't a currently-
    /// open lock, or a mapped [`std::io::Error`] if the host
    /// `hard_link` call itself fails.
    pub fn make_link_hard(&mut self, name: &str, dest_lock_addr: u32) -> Result<(), i32> {
        if let Some(done) = self.dev_make_link_hard(name, dest_lock_addr) {
            return done;
        }
        let vfs = self
            .vfs
            .as_ref()
            .ok_or(crate::dosfile::ERROR_OBJECT_NOT_FOUND)?;
        let resolved = vfs
            .resolve_with_amiga_path(name, ResolveMode::ParentMustExist)
            .map_err(|e| map_vfs_error(&e))?;
        if resolved.host_path.exists() {
            return Err(crate::dosfile::ERROR_OBJECT_EXISTS);
        }
        // `.uaem` names belong to the metadata sidecars, which the guest
        // never sees; a link by that name would be one the runtime then
        // writes through.
        if resolved
            .host_path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(dosmeta::is_sidecar_name_any_case)
        {
            return Err(crate::dosfile::ERROR_INVALID_COMPONENT_NAME);
        }
        vfs.check_writable(&resolved.host_path)
            .map_err(|e| map_vfs_error(&e))?;
        let dest_host_path = self
            .locks
            .get(&dest_lock_addr)
            .ok_or(ERROR_INVALID_LOCK)?
            .host_path
            .clone();
        // A hard link to a read-only file would be a writable name for it
        // (issue #455): nothing on the host can tell the two apart later.
        vfs.check_movable(&dest_host_path)
            .map_err(|e| map_vfs_error(&e))?;
        std::fs::hard_link(&dest_host_path, &resolved.host_path).map_err(|e| map_io_error(&e))
    }

    /// `MakeLink(name, dest, soft != FALSE)`'s soft-link half: `dest` is
    /// a `CPTR` to a `NUL`-terminated Amiga path string naming the
    /// link's target. `name` is resolved [`ResolveMode::ParentMustExist`]
    /// for the same reason [`Self::make_link_hard`] does.
    ///
    /// Judgment call: real soft-link targets are "resolved lazily" (the
    /// NDK autodoc's own wording for `MakeLink`) -- a filesystem only
    /// has to notice a soft link's target when something later tries to
    /// traverse it, not at `MakeLink` time itself. So `dest_amiga_path`
    /// is also resolved via [`ResolveMode::ParentMustExist`] -- the
    /// closest existing primitive that turns an Amiga path into a host
    /// path *without* requiring the target to already exist -- purely
    /// to get a host path string to embed in the symlink, not to
    /// validate the target. This means `MakeLink` can create a soft
    /// link to a target that doesn't exist yet, exactly as real
    /// AmigaOS permits.
    ///
    /// Fails with [`crate::dosfile::ERROR_OBJECT_EXISTS`] if something
    /// already exists at `name`, or whatever the host symlink call
    /// fails with -- see [`make_symlink`]'s doc for the Unix-vs-other-
    /// platforms story.
    pub fn make_link_soft(&mut self, name: &str, dest_amiga_path: &str) -> Result<(), i32> {
        if let Some(done) = self.dev_make_link_soft(name, dest_amiga_path) {
            return done;
        }
        let vfs = self
            .vfs
            .as_ref()
            .ok_or(crate::dosfile::ERROR_OBJECT_NOT_FOUND)?;
        let resolved = vfs
            .resolve_with_amiga_path(name, ResolveMode::ParentMustExist)
            .map_err(|e| map_vfs_error(&e))?;
        if resolved.host_path.exists() {
            return Err(crate::dosfile::ERROR_OBJECT_EXISTS);
        }
        // `.uaem` names belong to the metadata sidecars, which the guest
        // never sees; a link by that name would be one the runtime then
        // writes through.
        if resolved
            .host_path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(dosmeta::is_sidecar_name_any_case)
        {
            return Err(crate::dosfile::ERROR_INVALID_COMPONENT_NAME);
        }
        vfs.check_writable(&resolved.host_path)
            .map_err(|e| map_vfs_error(&e))?;
        let target_host_path = vfs
            .resolve(dest_amiga_path, ResolveMode::ParentMustExist)
            .map_err(|e| map_vfs_error(&e))?;
        make_symlink(&target_host_path, &resolved.host_path)
    }

    /// `ReadLink(port, lock, path, buffer, size)`'s underlying value:
    /// the raw target string a real host symlink at `lock`'s directory
    /// joined with the relative `path` component stores. `port` is
    /// accepted by the handler but never reaches here at all -- see
    /// [`read_link_handler`]'s doc for why ignoring it is safe.
    ///
    /// The returned bytes are the host symlink's target
    /// ([`std::fs::read_link`]) put back as an Amiga path when it lies in one
    /// of the volumes (`make_link_soft` stores the host path the guest's
    /// `SYS:orig.txt` resolved to, so `MakeLink` then `ReadLink` round-trips),
    /// and otherwise as the host stored it (a link made outside volamos, or
    /// pointing outside every volume). Real `ReadLink` is documented as handing
    /// back "the modified path string" for the caller (DOS itself, normally)
    /// to retry with, which is a name the guest can open.
    ///
    /// Fails with [`ERROR_INVALID_LOCK`] for an unknown `lock`,
    /// [`ERROR_OBJECT_WRONG_TYPE`] if the resolved host object exists
    /// but isn't a symlink, or a mapped [`std::io::Error`] for anything
    /// else (including the object simply not existing).
    pub fn read_link(&self, lock_addr: u32, rel_path: &str) -> Result<Vec<u8>, i32> {
        if let Some(done) = self.dev_read_link(lock_addr, rel_path) {
            return done;
        }
        let entry = self.locks.get(&lock_addr).ok_or(ERROR_INVALID_LOCK)?;
        // `rel_path` is guest text: join it only as plain names under the
        // lock's directory. `Path::join` with an absolute path discards
        // the lock entirely, which let a guest read any host symlink's
        // target (issue #358).
        // An empty component is the Amiga "parent" (a leading or doubled
        // `/`), which this lookup doesn't support: refuse rather than
        // silently reading the wrong directory.
        let mut target_path = entry.host_path.clone();
        for comp in rel_path.split('/') {
            let found = if crate::vfs::is_safe_component(comp) {
                crate::vfs::find_case_insensitive(&target_path, comp)
                    .map_err(|e| crate::dosfile::map_vfs_error(&e))?
            } else {
                None
            };
            target_path.push(found.ok_or(crate::dosfile::ERROR_OBJECT_NOT_FOUND)?);
        }
        let meta = std::fs::symlink_metadata(&target_path).map_err(|e| map_io_error(&e))?;
        if !meta.file_type().is_symlink() {
            return Err(ERROR_OBJECT_WRONG_TYPE);
        }
        let target = std::fs::read_link(&target_path).map_err(|e| map_io_error(&e))?;
        // Where the link points, as the guest names places: `SYS:orig.txt`, not
        // the host path `make_link_soft` stored (which the guest could not
        // open, and which names the host's layout). A target outside every
        // volume, or one the host made with a relative text, stays as it is.
        // The directory is mapped and the name put back on it, so a target that
        // is itself a link, or does not exist (yet), is named as it is.
        if target.is_absolute()
            && let (Some(parent), Some(leaf)) =
                (target.parent(), target.file_name().and_then(|n| n.to_str()))
            && let Some(dir) = self
                .vfs
                .as_ref()
                .and_then(|vfs| vfs.amiga_path_for_host_dir(parent))
        {
            let sep = if dir.ends_with(':') || dir.ends_with('/') {
                ""
            } else {
                "/"
            };
            return Ok(format!("{dir}{sep}{leaf}").into_bytes());
        }
        Ok(target.to_string_lossy().into_owned().into_bytes())
    }

    /// The name AmigaDOS gives an object reached as `amiga_path`, for
    /// `NameFromLock` and `NameFromFH`: its absolute name on its volume.
    /// A path through an assign (`C:`, `PROGDIR:`) is named from the host
    /// volume holding `host_path` (`SYS:C`). A path that starts with a
    /// volume keeps it, so two volumes over the same host directory stay
    /// apart, and so does an object outside every host volume, such as
    /// one on a mounted disk image or a generated file.
    pub(crate) fn name_on_volume(&self, amiga_path: &str, host_path: &Path) -> String {
        let leading = amiga_path.split_once(':').map_or("", |(name, _)| name);
        self.vfs
            .as_ref()
            .filter(|vfs| vfs.is_assign_name(leading))
            .and_then(|vfs| vfs.amiga_path_for_host_dir(host_path))
            .unwrap_or_else(|| amiga_path.to_string())
    }

    /// `NameFromLock(lock)`: the object's absolute name on its volume (see
    /// [`Self::name_on_volume`]). `lock == 0` resolves to the literal
    /// string `"SYS:"`, matching the RKRM's own documented quirk for the
    /// `ZERO` lock -- see the module docs. Fails with
    /// [`ERROR_INVALID_LOCK`] if `addr != 0` isn't a currently-open lock.
    pub fn name_from_lock(&self, addr: u32) -> Result<String, i32> {
        if addr == 0 {
            return Ok("SYS:".to_string());
        }
        let entry = self.locks.get(&addr).ok_or(ERROR_INVALID_LOCK)?;
        Ok(self.name_on_volume(&entry.amiga_path, &entry.host_path))
    }

    /// `ParentDir(lock)`: a [`SHARED_LOCK`] on the parent directory of
    /// `lock`'s target (`lock == 0` means the current directory). Returns
    /// `Ok(0)` (not an error -- `IoErr()` stays `0`) when `lock` is
    /// already at a volume root, matching real `ParentDir`'s "no parent"
    /// convention. Fails with [`ERROR_INVALID_LOCK`] if `addr != 0` isn't
    /// a currently-open lock.
    pub fn parent_dir(
        &mut self,
        heap: &mut GuestHeap,
        mem: &mut dyn AddressSpace,
        addr: u32,
    ) -> Result<u32, i32> {
        if let Some(parent) = self.dev_parent_dir(heap, mem, addr) {
            return parent;
        }
        let vfs = self
            .vfs
            .as_ref()
            .ok_or(crate::dosfile::ERROR_OBJECT_NOT_FOUND)?;
        let amiga_path = if addr == 0 {
            vfs.cwd().to_string()
        } else {
            self.locks
                .get(&addr)
                .ok_or(ERROR_INVALID_LOCK)?
                .amiga_path
                .clone()
        };

        let Some((vol, rest)) = amiga_path.split_once(':') else {
            return Err(crate::dosfile::ERROR_INVALID_COMPONENT_NAME);
        };
        let mut comps: Vec<&str> = rest.split('/').filter(|c| !c.is_empty()).collect();
        if comps.is_empty() {
            let vfs = self.vfs.as_ref().expect("checked above");
            if vfs.is_assign_name(vol) {
                // An assign root (`C:` -> `SYS:C`) has a parent: the
                // directory above its target. Re-resolve `C:/`; only a
                // real volume root has none (issue #362).
                return match vfs
                    .resolve_with_amiga_path(&format!("{vol}:/"), ResolveMode::MustExist)
                {
                    Ok(resolved) => self.new_lock(
                        heap,
                        mem,
                        resolved.host_path,
                        resolved.amiga_path,
                        SHARED_LOCK,
                    ),
                    Err(crate::vfs::VfsError::NotFound { .. }) => Ok(0),
                    Err(e) => Err(map_vfs_error(&e)),
                };
            }
            // Already at a volume root: "no parent", not an error.
            return Ok(0);
        }
        comps.pop();
        let parent_path = format!("{vol}:{}", comps.join("/"));

        let vfs = self.vfs.as_ref().expect("checked above");
        let resolved = vfs
            .resolve_with_amiga_path(&parent_path, ResolveMode::MustExist)
            .map_err(|e| map_vfs_error(&e))?;
        self.new_lock(
            heap,
            mem,
            resolved.host_path,
            resolved.amiga_path,
            SHARED_LOCK,
        )
    }

    /// `CurrentDir(lock)`: sets the `Vfs` current directory to `lock`'s
    /// path (`lock == 0` restores the initial current directory -- see
    /// the module docs), returning the *previous* current-dir lock's
    /// `BPTR` (`0` if there wasn't one yet), even if that lock has since
    /// been released.
    ///
    /// Never fails on the lock itself: real `CurrentDir` just swaps raw
    /// BPTRs (amitools#280 restores a directory after its lock went
    /// through `FreeDeviceProc`; issue #320). A lock still open, or one
    /// released but remembered in `released_lock_paths`, also moves the
    /// `Vfs` cwd; an address this runtime never issued (a guest-built
    /// or inherited BPTR) is stored but leaves the cwd as it was, since
    /// there is no path to resolve it to. Real AmigaDOS accepts a lock on a *file*, not just a
    /// directory, here -- confirmed via the AmigaDOS Manual's own
    /// `CurrentDir(lock); Open("", MODE_OLDFILE)` idiom, which it
    /// documents as relying on this exact case ("the empty string
    /// describing the object locked by the current directory ..., even
    /// if this locked object turns out to be a file"). See
    /// [`crate::vfs::Vfs::resolve_with_amiga_path`]'s matching special
    /// case for how a subsequent relative lookup against such a cwd
    /// resolves back to that same file.
    pub fn current_dir(&mut self, addr: u32) -> Result<u32, i32> {
        if let Some(entered) = self.dev_current_dir(addr) {
            return entered;
        }
        // Going to a host directory (or back to the start) leaves a device
        // one, but only once that has worked: a refused `CurrentDir` leaves
        // the process where it was.
        let device_cwd = self.dev_set_cwd(None);
        let result = self.current_dir_host(addr);
        match (&result, device_cwd) {
            (Ok(_), Some(cwd)) => self.dev_release_lock(cwd),
            (Err(_), cwd) => {
                self.dev_set_cwd(cwd);
            }
            _ => {}
        }
        result
    }

    fn current_dir_host(&mut self, addr: u32) -> Result<u32, i32> {
        if self.vfs.is_none() {
            return Err(crate::dosfile::ERROR_OBJECT_NOT_FOUND);
        }
        if self.initial_cwd.is_none() {
            self.initial_cwd = Some(self.vfs.as_ref().expect("checked above").cwd().to_string());
        }

        let new_path = if addr == 0 {
            self.initial_cwd.clone()
        } else {
            self.lock_amiga_path(addr)
        };

        if let Some(new_path) = new_path {
            let vfs = self.vfs.as_mut().expect("checked above");
            vfs.set_cwd(&new_path).map_err(|e| map_vfs_error(&e))?;
        }

        let old = self.current_dir_lock.map(bptr_from_addr).unwrap_or(0);
        self.current_dir_lock = if addr == 0 { None } else { Some(addr) };
        Ok(old)
    }

    /// The Amiga path a lock (or a lock already released, per
    /// [`Self::released_lock_paths`]) was taken on.
    pub(crate) fn lock_amiga_path(&self, addr: u32) -> Option<String> {
        self.locks
            .get(&addr)
            .map(|entry| entry.amiga_path.clone())
            .or_else(|| self.released_lock_paths.get(&addr).cloned())
    }

    /// `Examine(lock, fib)`: fills `fib` (a guest `struct FileInfoBlock`
    /// at `fib_addr`) from `addr`'s own target. If it's a directory, also
    /// (re)initializes `ExNext` iterator state for it. Returns `Ok(())`
    /// on success, or an `IoErr()` code (`ERROR_INVALID_LOCK` for an
    /// unknown lock; a mapped [`std::io::Error`] if `read_dir`/`metadata`
    /// fails on the host).
    pub fn examine(
        &mut self,
        mem: &mut dyn AddressSpace,
        addr: u32,
        fib_addr: u32,
    ) -> Result<(), i32> {
        if let Some(done) = self.dev_examine(mem, addr, fib_addr, false) {
            return done;
        }
        let entry = self.locks.get(&addr).ok_or(ERROR_INVALID_LOCK)?;
        let host_path = entry.host_path.clone();
        let display_name = own_display_name(&entry.amiga_path);

        let meta = std::fs::metadata(&host_path).map_err(|e| map_io_error(&e))?;
        let is_dir = meta.is_dir();
        let size = if is_dir { 0 } else { fib_size(meta.len()) };
        fill_fib(
            mem,
            fib_addr,
            &display_name,
            is_dir,
            size,
            &host_path,
            self.sidecars_on(&host_path),
        );

        if is_dir {
            let entries = merged_dir_entries(self, addr, &host_path)?;
            self.exnext.insert(
                addr,
                ExNextState {
                    entries,
                    next_index: 0,
                },
            );
        } else {
            self.exnext.remove(&addr);
        }
        Ok(())
    }

    /// `ExNext(lock, fib)`: fills `fib` from the next directory entry (in
    /// sorted order, established by the preceding `Examine`), or fails
    /// with [`ERROR_NO_MORE_ENTRIES`] once exhausted (or if `Examine`
    /// was never called on this lock -- there's nothing to iterate).
    /// Fails with [`ERROR_OBJECT_WRONG_TYPE`] if `addr`'s lock is on a
    /// file rather than a directory, and [`ERROR_INVALID_LOCK`] if it
    /// isn't a currently-open lock at all.
    pub fn ex_next(
        &mut self,
        mem: &mut dyn AddressSpace,
        addr: u32,
        fib_addr: u32,
    ) -> Result<(), i32> {
        if let Some(done) = self.dev_examine(mem, addr, fib_addr, true) {
            return done;
        }
        let entry = self.locks.get(&addr).ok_or(ERROR_INVALID_LOCK)?;
        if !entry.host_path.is_dir() {
            return Err(ERROR_OBJECT_WRONG_TYPE);
        }

        let Some(state) = self.exnext.get_mut(&addr) else {
            return Err(ERROR_NO_MORE_ENTRIES);
        };
        let Some((name, entry_path)) = state.entries.get(state.next_index).cloned() else {
            return Err(ERROR_NO_MORE_ENTRIES);
        };
        state.next_index += 1;

        let meta = std::fs::metadata(&entry_path).map_err(|e| map_io_error(&e))?;
        let is_dir = meta.is_dir();
        let size = if is_dir { 0 } else { fib_size(meta.len()) };
        fill_fib(
            mem,
            fib_addr,
            &name,
            is_dir,
            size,
            &entry_path,
            self.sidecars_on(&entry_path),
        );
        Ok(())
    }
}

/// Creates a real host symlink at `link` pointing at `target`, for
/// [`DosState::make_link_soft`].
///
/// Judgment call (issue #160): this project also cross-compiles to
/// Windows (`userdocs/Building-from-Source.md`), where creating a
/// symlink needs either elevated privileges or Developer Mode enabled
/// -- there's no way to know in advance whether the current process can
/// do it. Rather than attempting a Windows symlink and surfacing
/// whatever OS-specific permission error results (which `map_io_error`
/// has no principled way to distinguish from an ordinary permissions
/// failure), this build simply never attempts it on a non-Unix target:
/// it always reports [`crate::dosfile::ERROR_ACTION_NOT_KNOWN`], the
/// same code [`map_io_error`] itself already falls back to for any
/// unmapped host I/O error. There's no dedicated real-AmigaOS error
/// code for "this filesystem doesn't support soft links" in `dos.h`, so
/// this is a deliberate, documented choice rather than an attempt at a
/// faithful mapping -- the important property (per the issue) is just
/// that it's a clean `IoErr()`/`DOSFALSE` return, never a panic or
/// hang.
#[cfg(unix)]
fn make_symlink(target: &Path, link: &Path) -> Result<(), i32> {
    std::os::unix::fs::symlink(target, link).map_err(|e| map_io_error(&e))
}

/// See the `#[cfg(unix)]` twin above for the reasoning -- this build
/// target never attempts a host symlink at all.
#[cfg(not(unix))]
fn make_symlink(_target: &Path, _link: &Path) -> Result<(), i32> {
    Err(crate::dosfile::ERROR_ACTION_NOT_KNOWN)
}

/// The directory entry names at `host_path`, sorted byte-wise for
/// deterministic (parity-run-stable) enumeration order, with `.uaem`
/// sidecar files ([`crate::dosmeta`]) filtered out. The shared listing
/// behind both `Examine`'s `ExNext` iterator state and
/// [`crate::dosexall`]'s `ExAll` scans, so the two directory-listing
/// calls always agree on order and contents.
pub(crate) fn sorted_dir_entries(host_path: &Path) -> Result<Vec<String>, i32> {
    let mut names = Vec::new();
    for dirent in std::fs::read_dir(host_path).map_err(|e| map_io_error(&e))? {
        let dirent = dirent.map_err(|e| map_io_error(&e))?;
        // A name that is not text (Latin-1 bytes on a Linux host, say) has no
        // spelling the guest could give back to `Lock` or `Open`: it would only
        // come out as U+FFFD, a name no file has, and two such files as the
        // same one. It is left out of the listing, not made up.
        let Some(name) = dirent.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if !dosmeta::is_sidecar_name(&name) {
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}

/// A directory's entries for a listing: [`sorted_dir_entries`] of its host
/// directory, each with the host path its data comes from, plus the entries
/// the runtime provides there ([`crate::vfs::VirtualFiles`], such as the
/// audio mode file `VOLAMOS` in a `DEVS:AudioModes` of the user's own) that the
/// host does not have (a real entry wins, names compared without regard to
/// case). Sorted by name. `lock_addr` is the lock on the directory.
pub(crate) fn merged_dir_entries(
    dos: &DosState,
    lock_addr: u32,
    host_path: &Path,
) -> Result<Vec<(String, PathBuf)>, i32> {
    let mut entries: Vec<(String, PathBuf)> = sorted_dir_entries(host_path)?
        .into_iter()
        .map(|name| {
            let path = host_path.join(&name);
            (name, path)
        })
        .collect();
    let (Some(vfs), Some(lock)) = (&dos.vfs, dos.locks.get(&lock_addr)) else {
        return Ok(entries);
    };
    let mut added = false;
    for (name, path) in vfs.virtual_children(&lock.amiga_path) {
        // The directory is the generated one itself: listed already.
        if path.parent() == Some(host_path)
            || entries.iter().any(|(n, _)| n.eq_ignore_ascii_case(&name))
        {
            continue;
        }
        entries.push((name, path));
        added = true;
    }
    if added {
        entries.sort_by(|a, b| a.0.cmp(&b.0));
    }
    Ok(entries)
}

/// Clamps a host file's real `u64` length to `fib_Size`'s `u32` field.
/// `fib_Size` is a 32-bit field on real AmigaOS too, so this mirrors a
/// genuine hardware limitation rather than inventing a new one -- but
/// a plain `as u32` truncation (rather than a clamp) silently *wraps*:
/// a 4 GiB + 10 byte host file would report a `fib_Size` of 10, an
/// arbitrary, wrong, and typically much *smaller* value that could
/// mislead `Copy`/`List`/any size-checking guest logic far more than
/// real AmigaOS's own honest "too big to represent" failure mode.
pub(crate) fn fib_size(host_len: u64) -> u32 {
    host_len.min(u32::MAX as u64) as u32
}

/// The "own name" of a lock's target, for `Examine`: the last component
/// of its normalized Amiga path, or (for a volume root, which has no
/// components) the volume name itself.
pub(crate) fn own_display_name(amiga_path: &str) -> String {
    let (vol, rest) = amiga_path.split_once(':').unwrap_or((amiga_path, ""));
    match rest.rsplit('/').find(|c| !c.is_empty()) {
        Some(last) => last.to_string(),
        None => vol.to_string(),
    }
}

/// Allocates a zeroed `sizeof(struct FileLock)`-byte block on `heap` and
/// fills `fl_Key`/`fl_Access` (see the module docs).
fn alloc_lock_struct(
    heap: &mut GuestHeap,
    mem: &mut dyn AddressSpace,
    key: u32,
    access: i32,
) -> Result<u32, crate::guestmem::GuestHeapError> {
    let addr = heap.alloc(&mut *mem, FILE_LOCK_SIZE)?;
    for i in 0..FILE_LOCK_SIZE {
        mem.write_u8(addr.wrapping_add(i), 0);
    }
    mem.write_u32(addr.wrapping_add(FL_KEY_OFFSET), key);
    mem.write_u32(addr.wrapping_add(FL_ACCESS_OFFSET), access as u32);
    Ok(addr)
}

/// `fib_DiskKey` for the host file or directory at `host_path`.
///
/// FFS stores the block number of the object's header there, a different
/// number for each file and directory on a volume (AROS's FFS handler,
/// `rom/filesys/afs/main.c`, sets it to `header_block`), and a libc
/// `stat()` returns it as `st_ino`: libnix's `__stat.c` does
/// `st_ino = fib->fib_DiskKey`.
/// Programs compare `st_dev` and `st_ino` to recognize the same file, as
/// GCC's preprocessor does to drop duplicate include directories, so a
/// key that is the same for every file makes them all one (issue #569).
/// A host volume has no header blocks; the host's inode number, folded
/// to 32 bits, is as unique and stays the same between calls. Elsewhere,
/// a hash of the path stands in for it. Never 0, which code such as
/// libnix's `nftw()` takes for "no inode".
fn host_disk_key(host_path: &Path) -> u32 {
    #[cfg(unix)]
    let id = {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(host_path).map_or(0, |m| m.ino())
    };
    #[cfg(not(unix))]
    let id = {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        host_path.hash(&mut hasher);
        hasher.finish()
    };
    ((id ^ (id >> 32)) as u32).max(1)
}

/// Fills a guest `struct FileInfoBlock` at `fib_addr` for an entry named
/// `name` at `host_path` (a file if `is_dir` is false, in which case
/// `size` is its byte length; `size` is ignored -- written as `0` --
/// for a directory). `fib_Protection`/`fib_Date`/`fib_Comment` come from
/// `host_path`'s `.uaem` sidecar if one exists ([`crate::dosmeta`]),
/// else `0` protection bits, no comment, and the host file's own
/// modification time (issue #287) -- see the module docs for the
/// field-by-field layout and why the date is no longer a fixed epoch.
pub(crate) fn fill_fib(
    mem: &mut dyn AddressSpace,
    fib_addr: u32,
    name: &str,
    is_dir: bool,
    size: u32,
    host_path: &Path,
    sidecars: bool,
) {
    let entry_type = if is_dir {
        ENTRY_TYPE_DIR
    } else {
        ENTRY_TYPE_FILE
    };
    let num_blocks = size.div_ceil(BLOCK_SIZE);
    // fib_Date: the sidecar's date when it has one (SetFileDate wrote
    // it, so it is the guest's own answer), else the host file's
    // modification time (issue #287) -- which is what vamos reports,
    // what FS-UAE and Amiberry report for a directory
    // hard drive, and what anything comparing dates needs: with a
    // fixed epoch, `make`, `List SINCE` and a libc `stat()` all saw
    // every file as equally ancient, including one the guest had just
    // written.
    let meta = dosmeta::read_or_host_date(host_path, sidecars);

    mem.write_u32(
        fib_addr.wrapping_add(FIB_DISKKEY_OFFSET),
        host_disk_key(host_path),
    );
    mem.write_u32(
        fib_addr.wrapping_add(FIB_DIRENTRYTYPE_OFFSET),
        entry_type as u32,
    );

    let truncated_name: &str = {
        let mut end = name.len().min(FIB_FILENAME_MAX_CHARS);
        while end > 0 && !name.is_char_boundary(end) {
            end -= 1;
        }
        &name[..end]
    };
    write_c_string(
        mem,
        fib_addr.wrapping_add(FIB_FILENAME_OFFSET),
        truncated_name.as_bytes(),
    );

    mem.write_u32(fib_addr.wrapping_add(FIB_PROTECTION_OFFSET), meta.prot);
    mem.write_u32(
        fib_addr.wrapping_add(FIB_ENTRYTYPE_OFFSET),
        entry_type as u32,
    );
    mem.write_u32(fib_addr.wrapping_add(FIB_SIZE_OFFSET), size);
    mem.write_u32(fib_addr.wrapping_add(FIB_NUMBLOCKS_OFFSET), num_blocks);
    // fib_Date: from the sidecar if present, else the fixed AmigaOS
    // epoch -- see the module docs' "Examine/ExNext" section and
    // crate::dosmeta's own docs on why this doesn't reintroduce
    // host-mtime non-determinism.
    mem.write_u32(fib_addr.wrapping_add(FIB_DATE_OFFSET), meta.date.0 as u32);
    mem.write_u32(
        fib_addr.wrapping_add(FIB_DATE_OFFSET).wrapping_add(4),
        meta.date.1 as u32,
    );
    mem.write_u32(
        fib_addr.wrapping_add(FIB_DATE_OFFSET).wrapping_add(8),
        meta.date.2 as u32,
    );
    // fib_Comment: from the sidecar if present, else empty (TEXT
    // fib_Comment[80], NDK dos/dos.h -- not a BSTR, same fix as
    // fib_FileName above).
    write_c_string(
        mem,
        fib_addr.wrapping_add(FIB_COMMENT_OFFSET),
        // A sidecar can hold a longer comment than the field (written by
        // another tool, or before SetComment checked): truncate rather
        // than run past the FileInfoBlock.
        {
            let comment = meta.comment.as_deref().unwrap_or(b"");
            &comment[..comment.len().min(crate::dosfile::MAX_COMMENT_LEN)]
        },
    );
    // fib_OwnerUID/fib_OwnerGID: a host file has no Amiga owner (see
    // crate::dosowner). Written, not left alone: the block is the guest's,
    // and one on its stack holds whatever was there.
    mem.write_u32(fib_addr.wrapping_add(FIB_OWNER_OFFSET), 0);
}

// --- LVO handlers ---

/// `Lock` (`D1` = name `CString*`, `D2` = access mode). `D0` = `BPTR` or
/// `0` (+`IoErr()` set).
fn lock_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let name_ptr = ctx.cpu.data_register(DataRegister(1));
    let name = crate::guestmem::guest_name(&read_c_string(ctx.mem, name_ptr));
    let access_mode = ctx.cpu.data_register(DataRegister(2)) as i32;
    match ctx.dos.lock(ctx.heap, ctx.mem, &name, access_mode) {
        Ok(bptr) => ctx.cpu.set_data_register(DataRegister(0), bptr),
        Err(code) => {
            ctx.dos.set_io_err(code);
            ctx.cpu.set_data_register(DataRegister(0), 0);
        }
    }
    Ok(())
}

/// `CreateDir` (`D1` = name `CString*`). `D0` = `BPTR` (an
/// [`EXCLUSIVE_LOCK`] on the new directory) or `0` (+`IoErr()` set).
fn create_dir_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let name_ptr = ctx.cpu.data_register(DataRegister(1));
    let name = crate::guestmem::guest_name(&read_c_string(ctx.mem, name_ptr));
    match ctx.dos.create_dir(ctx.heap, ctx.mem, &name) {
        Ok(bptr) => ctx.cpu.set_data_register(DataRegister(0), bptr),
        Err(code) => {
            ctx.dos.set_io_err(code);
            ctx.cpu.set_data_register(DataRegister(0), 0);
        }
    }
    Ok(())
}

/// `SameLock` (`D1`/`D2` = `BPTR`s). `D0` = `LOCK_SAME`/
/// `LOCK_SAME_VOLUME`/`LOCK_DIFFERENT`.
fn same_lock_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let bptr1 = ctx.cpu.data_register(DataRegister(1));
    let bptr2 = ctx.cpu.data_register(DataRegister(2));
    let result = ctx
        .dos
        .same_lock(addr_from_bptr(bptr1), addr_from_bptr(bptr2));
    ctx.cpu.set_data_register(DataRegister(0), result as u32);
    Ok(())
}

/// `SameDevice` (`D1`/`D2` = `BPTR`s). `D0` = `DOSTRUE`/`DOSFALSE`; `IoErr` is
/// untouched (the autodoc lists none). Semantics from NDK 3.2 `dos.doc`, see
/// [`DosState::same_device`]. Found needed by the AROS nightly's `Copy ...
/// ALL`, which asks it before copying a directory tree.
fn same_device_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let bptr1 = ctx.cpu.data_register(DataRegister(1));
    let bptr2 = ctx.cpu.data_register(DataRegister(2));
    let same = ctx
        .dos
        .same_device(addr_from_bptr(bptr1), addr_from_bptr(bptr2));
    ctx.cpu
        .set_data_register(DataRegister(0), if same { DOSTRUE } else { DOSFALSE });
    Ok(())
}

/// `DeleteFile` (`D1` = name `CString*`). `D0` = `DOSTRUE`/`DOSFALSE`
/// (+ `IoErr()` set on failure).
fn delete_file_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let name_ptr = ctx.cpu.data_register(DataRegister(1));
    let name = crate::guestmem::guest_name(&read_c_string(ctx.mem, name_ptr));
    match ctx.dos.delete_file(&name) {
        Ok(()) => ctx.cpu.set_data_register(DataRegister(0), DOSTRUE),
        Err(code) => {
            ctx.dos.set_io_err(code);
            ctx.cpu.set_data_register(DataRegister(0), DOSFALSE);
        }
    }
    Ok(())
}

/// `Rename` (`D1` = old name `CString*`, `D2` = new name `CString*`).
/// `D0` = `DOSTRUE`/`DOSFALSE` (+ `IoErr()` set on failure).
fn rename_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let old_ptr = ctx.cpu.data_register(DataRegister(1));
    let new_ptr = ctx.cpu.data_register(DataRegister(2));
    let old_name = crate::guestmem::guest_name(&read_c_string(ctx.mem, old_ptr));
    let new_name = crate::guestmem::guest_name(&read_c_string(ctx.mem, new_ptr));
    match ctx.dos.rename(&old_name, &new_name) {
        Ok(()) => ctx.cpu.set_data_register(DataRegister(0), DOSTRUE),
        Err(code) => {
            ctx.dos.set_io_err(code);
            ctx.cpu.set_data_register(DataRegister(0), DOSFALSE);
        }
    }
    Ok(())
}

/// `UnLock` (`D1` = `BPTR`). No return value (real `UnLock` is `void`).
fn unlock_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let bptr = ctx.cpu.data_register(DataRegister(1));
    let addr = addr_from_bptr(bptr);
    ctx.dos.unlock(ctx.heap, addr);
    Ok(())
}

/// `DupLock` (`D1` = `BPTR`). `D0` = new `BPTR` or `0` (+`IoErr()` set on
/// failure; `DupLock(0)` is `0` with no error).
fn dup_lock_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let bptr = ctx.cpu.data_register(DataRegister(1));
    let addr = addr_from_bptr(bptr);
    match ctx.dos.dup_lock(ctx.heap, ctx.mem, addr) {
        Ok(new_bptr) => ctx.cpu.set_data_register(DataRegister(0), new_bptr),
        Err(code) => {
            ctx.dos.set_io_err(code);
            ctx.cpu.set_data_register(DataRegister(0), 0);
        }
    }
    Ok(())
}

/// `DupLockFromFH` (`D1` = `BPTR` filehandle). `D0` = new lock `BPTR`
/// or `0`; no `IoErr()` code is set on failure, matching real
/// `DupLockFromFH`'s own undocumented-error-code contract.
fn dup_lock_from_fh_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let fh = ctx.cpu.data_register(DataRegister(1));
    let addr = addr_from_bptr(fh);
    let new_bptr = ctx.dos.dup_lock_from_fh(ctx.heap, ctx.mem, addr);
    ctx.cpu.set_data_register(DataRegister(0), new_bptr);
    Ok(())
}

/// `ParentOfFH` (`D1` = `BPTR` filehandle). `D0` = parent lock `BPTR`
/// or `0`; no `IoErr()` code is set on failure, matching real
/// `ParentOfFH`'s own undocumented-error-code contract.
fn parent_of_fh_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let fh = ctx.cpu.data_register(DataRegister(1));
    let addr = addr_from_bptr(fh);
    let parent_bptr = ctx.dos.parent_of_fh(ctx.heap, ctx.mem, addr);
    ctx.cpu.set_data_register(DataRegister(0), parent_bptr);
    Ok(())
}

/// `ExamineFH` (`D1` = `BPTR` filehandle, `D2` = `struct
/// FileInfoBlock*`). `D0` = `DOSTRUE`/`DOSFALSE`.
fn examine_fh_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let fh = ctx.cpu.data_register(DataRegister(1));
    let fib_addr = ctx.cpu.data_register(DataRegister(2));
    let addr = addr_from_bptr(fh);
    match ctx.dos.examine_fh(ctx.mem, addr, fib_addr) {
        Ok(()) => ctx.cpu.set_data_register(DataRegister(0), DOSTRUE),
        Err(code) => {
            ctx.dos.set_io_err(code);
            ctx.cpu.set_data_register(DataRegister(0), DOSFALSE);
        }
    }
    Ok(())
}

/// `GetCurrentDirName` (`D1` = buffer, `D2` = buffer size in bytes).
/// `D0` = `DOSTRUE`/`DOSFALSE`. Same truncation convention
/// [`crate::dosfile`]'s `GetProgramName` handler uses (copies what
/// fits, NUL-terminates either way, reports [`crate::dospattern::
/// ERROR_LINE_TOO_LONG`] on truncation) -- real `GetCurrentDirName`
/// documents a generic "failure code" on truncation without naming one
/// specifically, so this reuses the sibling call's own choice rather
/// than inventing a second convention.
fn get_current_dir_name_handler<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
) -> Result<(), DispatchError> {
    let buf = ctx.cpu.data_register(DataRegister(1));
    let len = ctx.cpu.data_register(DataRegister(2)) as i32;

    // `len <= 0`: no room even for the NUL, so nothing may be written (and
    // `len - 1` would overflow for `i32::MIN`).
    if len <= 0 {
        ctx.dos.set_io_err(crate::dospattern::ERROR_LINE_TOO_LONG);
        ctx.cpu.set_data_register(DataRegister(0), DOSFALSE);
        return Ok(());
    }

    let name = match ctx.dos.current_dir_name() {
        Ok(name) => name,
        Err(code) => {
            ctx.dos.set_io_err(code);
            ctx.mem.write_u8(buf, 0);
            ctx.cpu.set_data_register(DataRegister(0), DOSFALSE);
            return Ok(());
        }
    };
    let name_bytes = name.as_bytes();
    let capacity = (len - 1) as usize;
    let (copy_len, ok) = if name_bytes.len() > capacity {
        (capacity, false)
    } else {
        (name_bytes.len(), true)
    };
    for (i, &b) in name_bytes[..copy_len].iter().enumerate() {
        ctx.mem.write_u8(buf.wrapping_add(i as u32), b);
    }
    ctx.mem.write_u8(buf.wrapping_add(copy_len as u32), 0);

    if !ok {
        ctx.dos.set_io_err(crate::dospattern::ERROR_LINE_TOO_LONG);
    }
    ctx.cpu
        .set_data_register(DataRegister(0), if ok { DOSTRUE } else { DOSFALSE });
    Ok(())
}

/// `ChangeMode` (`D1` = `type` [`CHANGE_LOCK`]/[`CHANGE_FH`], `D2` =
/// `BPTR` lock or filehandle, `D3` = new mode). `D0` =
/// `DOSTRUE`/`DOSFALSE`. No `IoErr()` code is set on failure -- the real
/// autodoc documents only a boolean `BOOL success` result, no error
/// code to go with it.
fn change_mode_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let change_type = ctx.cpu.data_register(DataRegister(1)) as i32;
    let object_bptr = ctx.cpu.data_register(DataRegister(2));
    let newmode = ctx.cpu.data_register(DataRegister(3)) as i32;
    let object_addr = addr_from_bptr(object_bptr);
    let ok = ctx.dos.change_mode(change_type, object_addr, newmode);
    ctx.cpu
        .set_data_register(DataRegister(0), if ok { DOSTRUE } else { DOSFALSE });
    Ok(())
}

/// `MakeLink` (`D1` = name `CString*`, `D2` = `dest` -- a `BPTR` lock
/// for a hard link, or a `CString*` Amiga path for a soft link, per
/// `D3` -- `D3` = `soft`, `FALSE` (`0`) for a hard link). `D0` =
/// `DOSTRUE`/`DOSFALSE` (+`IoErr()` set on failure). See
/// [`DosState::make_link_hard`]/[`DosState::make_link_soft`]'s docs.
fn make_link_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let name_ptr = ctx.cpu.data_register(DataRegister(1));
    let name = crate::guestmem::guest_name(&read_c_string(ctx.mem, name_ptr));
    let dest = ctx.cpu.data_register(DataRegister(2));
    let soft = ctx.cpu.data_register(DataRegister(3)) != 0;

    let result = if soft {
        let dest_path = crate::guestmem::guest_name(&read_c_string(ctx.mem, dest));
        ctx.dos.make_link_soft(&name, &dest_path)
    } else {
        ctx.dos.make_link_hard(&name, addr_from_bptr(dest))
    };
    match result {
        Ok(()) => ctx.cpu.set_data_register(DataRegister(0), DOSTRUE),
        Err(code) => {
            ctx.dos.set_io_err(code);
            ctx.cpu.set_data_register(DataRegister(0), DOSFALSE);
        }
    }
    Ok(())
}

/// `ReadLink` (`D1` = `port` [`struct MsgPort*`], `D2` = `lock` `BPTR`,
/// `D3` = path `CString*`, `D4` = buffer, `D5` = buffer size). `D0` =
/// `DOSTRUE`/`DOSFALSE` (+`IoErr()` set on failure).
///
/// `port` is read (so the real register convention is honored) but
/// never used: real `ReadLink` is normally called by DOS itself, not a
/// guest program directly, after a filesystem handler process's own
/// packet reply comes back `ERROR_IS_SOFT_LINK` -- `port` identifies
/// *that handler process* so a real, multi-process AmigaOS can route
/// the follow-up request back to it. This runtime has no real
/// per-filesystem handler process for ordinary volumes (same posture as
/// [`crate::dosdevproc`]/[`crate::dospkt`]'s own "no real handler
/// process" scope -- see those modules' docs), and
/// [`DosState::read_link`] resolves everything directly from
/// `self.locks` plus the host filesystem instead of going through a
/// packet at all -- so there's no handler for `port` to identify in the
/// first place, and accepting-and-ignoring it changes nothing
/// observable for any guest program.
fn read_link_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let _port = ctx.cpu.data_register(DataRegister(1));
    let lock_bptr = ctx.cpu.data_register(DataRegister(2));
    let path_ptr = ctx.cpu.data_register(DataRegister(3));
    let buf = ctx.cpu.data_register(DataRegister(4));
    let size = ctx.cpu.data_register(DataRegister(5)) as i32;

    let lock_addr = addr_from_bptr(lock_bptr);
    let path = crate::guestmem::guest_name(&read_c_string(ctx.mem, path_ptr));

    let target = match ctx.dos.read_link(lock_addr, &path) {
        Ok(t) => t,
        Err(code) => {
            ctx.dos.set_io_err(code);
            ctx.cpu.set_data_register(DataRegister(0), DOSFALSE);
            return Ok(());
        }
    };

    // Same truncation convention as `get_current_dir_name_handler`:
    // copy what fits, NUL-terminate either way, report
    // `ERROR_LINE_TOO_LONG` on truncation (real `ReadLink` documents no
    // specific code for this, so this reuses the sibling call's own
    // choice rather than inventing a second convention).
    if size <= 0 {
        ctx.dos.set_io_err(crate::dospattern::ERROR_LINE_TOO_LONG);
        ctx.cpu.set_data_register(DataRegister(0), DOSFALSE);
        return Ok(());
    }
    let capacity = (size - 1) as usize;
    let (copy_len, ok) = if target.len() > capacity {
        (capacity, false)
    } else {
        (target.len(), true)
    };
    for (i, &b) in target[..copy_len].iter().enumerate() {
        ctx.mem.write_u8(buf.wrapping_add(i as u32), b);
    }
    ctx.mem.write_u8(buf.wrapping_add(copy_len as u32), 0);

    if !ok {
        ctx.dos.set_io_err(crate::dospattern::ERROR_LINE_TOO_LONG);
    }
    ctx.cpu
        .set_data_register(DataRegister(0), if ok { DOSTRUE } else { DOSFALSE });
    Ok(())
}

/// `ParentDir` (`D1` = `BPTR`). `D0` = new `BPTR`, or `0` (with `IoErr()`
/// left untouched -- "no parent" isn't an error -- unless `D1` itself was
/// an invalid lock, which does set `IoErr()`).
fn parent_dir_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let bptr = ctx.cpu.data_register(DataRegister(1));
    let addr = addr_from_bptr(bptr);
    match ctx.dos.parent_dir(ctx.heap, ctx.mem, addr) {
        Ok(new_bptr) => ctx.cpu.set_data_register(DataRegister(0), new_bptr),
        Err(code) => {
            ctx.dos.set_io_err(code);
            ctx.cpu.set_data_register(DataRegister(0), 0);
        }
    }
    Ok(())
}

/// `CurrentDir` (`D1` = `BPTR`). `D0` = the *previous* current-dir lock's
/// `BPTR` (`0` if there wasn't one), or `0` with `IoErr()` set on
/// failure. On success also writes `D1` into the calling process's
/// `pr_CurrentDir` ([`crate::exectask::PR_CURRENT_DIR_OFFSET`]), the
/// field real `CurrentDir` swaps (`<dos/dosextens.h>`), so guests that
/// read it directly agree with relative-path resolution -- same pattern
/// as `SelectInput`'s `pr_CIS` write.
fn current_dir_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let bptr = ctx.cpu.data_register(DataRegister(1));
    let addr = addr_from_bptr(bptr);
    match ctx.dos.current_dir(addr) {
        Ok(old_bptr) => {
            ctx.mem.write_u32(
                ctx.current_task + crate::exectask::PR_CURRENT_DIR_OFFSET,
                bptr,
            );
            ctx.cpu.set_data_register(DataRegister(0), old_bptr)
        }
        Err(code) => {
            ctx.dos.set_io_err(code);
            ctx.cpu.set_data_register(DataRegister(0), 0);
        }
    }
    Ok(())
}

/// `NameFromLock` (`D1` = `BPTR` lock, `D2` = buffer, `D3` = buffer
/// capacity). `D0` = `DOSTRUE`/`DOSFALSE` (`DOSFALSE` + `IoErr()` =
/// [`crate::dospattern::ERROR_LINE_TOO_LONG`] if the path doesn't fit).
fn name_from_lock_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let bptr = ctx.cpu.data_register(DataRegister(1));
    let buf_addr = ctx.cpu.data_register(DataRegister(2));
    let cap = ctx.cpu.data_register(DataRegister(3)) as usize;
    let addr = addr_from_bptr(bptr);

    // No room even for the NUL: write nothing rather than one byte past the buffer.
    if cap == 0 {
        ctx.dos.set_io_err(crate::dospattern::ERROR_LINE_TOO_LONG);
        ctx.cpu.set_data_register(DataRegister(0), DOSFALSE);
        return Ok(());
    }

    match ctx.dos.name_from_lock(addr) {
        Ok(path) if path.len() < cap => {
            write_c_string(ctx.mem, buf_addr, path.as_bytes());
            ctx.cpu.set_data_register(DataRegister(0), DOSTRUE);
        }
        Ok(path) => {
            let mut truncated = path.into_bytes();
            truncated.truncate(cap.saturating_sub(1));
            write_c_string(ctx.mem, buf_addr, &truncated);
            ctx.dos.set_io_err(crate::dospattern::ERROR_LINE_TOO_LONG);
            ctx.cpu.set_data_register(DataRegister(0), DOSFALSE);
        }
        Err(code) => {
            ctx.dos.set_io_err(code);
            ctx.cpu.set_data_register(DataRegister(0), DOSFALSE);
        }
    }
    Ok(())
}

/// `Examine` (`D1` = `BPTR` lock, `D2` = `struct FileInfoBlock*`). `D0` =
/// `DOSTRUE`/`DOSFALSE`.
fn examine_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let bptr = ctx.cpu.data_register(DataRegister(1));
    let fib_addr = ctx.cpu.data_register(DataRegister(2));
    let addr = addr_from_bptr(bptr);
    match ctx.dos.examine(ctx.mem, addr, fib_addr) {
        Ok(()) => ctx.cpu.set_data_register(DataRegister(0), DOSTRUE),
        Err(code) => {
            ctx.dos.set_io_err(code);
            ctx.cpu.set_data_register(DataRegister(0), DOSFALSE);
        }
    }
    Ok(())
}

/// `ExNext` (`D1` = `BPTR` lock, `D2` = `struct FileInfoBlock*`). `D0` =
/// `DOSTRUE`/`DOSFALSE`.
fn ex_next_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let bptr = ctx.cpu.data_register(DataRegister(1));
    let fib_addr = ctx.cpu.data_register(DataRegister(2));
    let addr = addr_from_bptr(bptr);
    match ctx.dos.ex_next(ctx.mem, addr, fib_addr) {
        Ok(()) => ctx.cpu.set_data_register(DataRegister(0), DOSTRUE),
        Err(code) => {
            ctx.dos.set_io_err(code);
            ctx.cpu.set_data_register(DataRegister(0), DOSFALSE);
        }
    }
    Ok(())
}

/// Registers every T11 lock/`Examine`/`ExNext` handler onto
/// [`DOS_LIBRARY_BASE`], looked up by name through [`DOS_LVOS`]. Called
/// from [`crate::dispatch::Runtime::new`] right alongside
/// [`crate::dosfile::register_dos_handlers`] -- like that function, these
/// handlers work (failing cleanly with `IoErr()` set) even without a
/// `Vfs` installed.
pub fn register_lock_handlers<C: Cpu + 'static>(table: &mut LibraryTable<C>, mem: &mut C::Memory) {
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
    reg!("Lock", lock_handler::<C>);
    reg!("CreateDir", create_dir_handler::<C>);
    reg!("SameLock", same_lock_handler::<C>);
    reg!("SameDevice", same_device_handler::<C>);
    reg!("DeleteFile", delete_file_handler::<C>);
    reg!("Rename", rename_handler::<C>);
    reg!("UnLock", unlock_handler::<C>);
    reg!("DupLock", dup_lock_handler::<C>);
    reg!("DupLockFromFH", dup_lock_from_fh_handler::<C>);
    reg!("Examine", examine_handler::<C>);
    reg!("ExamineFH", examine_fh_handler::<C>);
    reg!("ExNext", ex_next_handler::<C>);
    reg!("CurrentDir", current_dir_handler::<C>);
    reg!("GetCurrentDirName", get_current_dir_name_handler::<C>);
    reg!("ParentDir", parent_dir_handler::<C>);
    reg!("ParentOfFH", parent_of_fh_handler::<C>);
    reg!("NameFromLock", name_from_lock_handler::<C>);
    reg!("ChangeMode", change_mode_handler::<C>);
    reg!("MakeLink", make_link_handler::<C>);
    reg!("ReadLink", read_link_handler::<C>);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{M68kCpu, TRAP_TABLE_END};
    use crate::dispatch::{Runtime, StartConfig};
    use crate::dosfile::{ERROR_OBJECT_NOT_FOUND, MODE_NEWFILE, MODE_OLDFILE, MODE_READWRITE};
    use crate::memory::FlatMemory;
    use crate::vfs::{Vfs, VfsConfig};
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn fib_size_clamps_rather_than_wrapping() {
        // Code review finding: a plain `as u32` truncation silently
        // wraps a >=4GiB host file's real length into an arbitrary,
        // wrong, often much-smaller fib_Size -- clamping to u32::MAX
        // is honest about the real 32-bit-field limitation instead.
        assert_eq!(fib_size(0), 0);
        assert_eq!(fib_size(100), 100);
        assert_eq!(fib_size(u32::MAX as u64), u32::MAX);
        assert_eq!(
            fib_size(u32::MAX as u64 + 10),
            u32::MAX,
            "must clamp, not wrap to 10"
        );
    }

    /// A unique temp directory, cleaned up on drop.
    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let path = std::env::temp_dir().join(format!("volamos-doslock-test-{tag}-{pid}-{n}"));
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

    // --- DosState unit tests ---

    #[test]
    fn lock_existing_file_succeeds() {
        let tmp = TempDir::new("lockfile");
        fs::write(tmp.path().join("f.txt"), b"hi").unwrap();
        let mut heap = GuestHeap::new(0x1000, 0x4000);
        let mut mem = FlatMemory::new(0x4000);
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        let bptr = dos
            .lock(&mut heap, &mut mem, "SYS:f.txt", SHARED_LOCK)
            .expect("lock should succeed");
        assert_ne!(bptr, 0);
    }

    #[test]
    fn lock_is_denied_while_the_file_is_open_with_mode_newfile() {
        let tmp = TempDir::new("locknewfile");
        let mut heap = GuestHeap::new(0x1000, 0x4000);
        let mut mem = FlatMemory::new(0x4000);
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        let fh = addr_from_bptr(
            dos.open(&mut heap, &mut mem, "SYS:f.txt", MODE_NEWFILE)
                .unwrap(),
        );

        // Also by another spelling of its name, and through a lock on its
        // directory.
        for name in ["SYS:f.txt", "F.TXT"] {
            assert_eq!(
                dos.lock(&mut heap, &mut mem, name, SHARED_LOCK),
                Err(ERROR_OBJECT_IN_USE),
                "{name}"
            );
        }
        let dir = addr_from_bptr(dos.lock(&mut heap, &mut mem, "SYS:", SHARED_LOCK).unwrap());
        assert_eq!(
            dos.locate_object(&mut heap, &mut mem, dir, "f.txt", SHARED_LOCK),
            Err(ERROR_OBJECT_IN_USE)
        );

        assert!(dos.close(&mut heap, fh));
        dos.lock(&mut heap, &mut mem, "SYS:f.txt", SHARED_LOCK)
            .expect("a closed file can be locked");
    }

    #[test]
    fn lock_is_denied_while_a_packet_opened_handle_is_exclusive() {
        let tmp = TempDir::new("lockfindoutput");
        let mut heap = GuestHeap::new(0x1000, 0x4000);
        let mut mem = FlatMemory::new(0x4000);
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        let fh = 0x2000;

        dos.open_into_handle(fh, 0, "SYS:f.txt", MODE_NEWFILE)
            .unwrap();
        assert_eq!(
            dos.lock(&mut heap, &mut mem, "SYS:f.txt", SHARED_LOCK),
            Err(ERROR_OBJECT_IN_USE)
        );

        // The handle is the guest's: it can open another file with it.
        dos.open_into_handle(fh, 0, "SYS:g.txt", MODE_NEWFILE)
            .unwrap();
        dos.lock(&mut heap, &mut mem, "SYS:f.txt", SHARED_LOCK)
            .expect("the handle is now the other file's");
    }

    #[test]
    fn a_file_open_with_mode_newfile_is_in_use() {
        let tmp = TempDir::new("newfile-in-use");
        let mut heap = GuestHeap::new(0x1000, 0x4000);
        let mut mem = FlatMemory::new(0x4000);
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        let fh = addr_from_bptr(
            dos.open(&mut heap, &mut mem, "SYS:f.txt", MODE_NEWFILE)
                .unwrap(),
        );
        dos.write(fh, b"hi").unwrap();

        for mode in [MODE_OLDFILE, MODE_READWRITE, MODE_NEWFILE] {
            assert_eq!(
                dos.open(&mut heap, &mut mem, "SYS:f.txt", mode),
                Err(ERROR_OBJECT_IN_USE),
                "{mode}"
            );
            assert_eq!(
                dos.open_into_handle(0x2000, 0, "SYS:f.txt", mode),
                Err(ERROR_OBJECT_IN_USE),
                "{mode}"
            );
        }
        assert_eq!(
            dos.rename("SYS:f.txt", "SYS:g.txt"),
            Err(ERROR_OBJECT_IN_USE)
        );
        assert_eq!(dos.delete_file("SYS:f.txt"), Err(ERROR_OBJECT_IN_USE));
        assert_eq!(
            crate::dosprotect::set_protection(&dos, "SYS:f.txt", 0),
            Err(ERROR_OBJECT_IN_USE)
        );
        assert_eq!(
            crate::dossetfiledate::set_file_date(&dos, &mem, "SYS:f.txt", 0x3000),
            Err(ERROR_OBJECT_IN_USE)
        );
        assert_eq!(dos.dup_lock_from_fh(&mut heap, &mut mem, fh), 0);
        assert_eq!(dos.io_err(), ERROR_OBJECT_IN_USE);
        assert_eq!(fs::read(tmp.path().join("f.txt")).unwrap(), b"hi");

        assert!(dos.close(&mut heap, fh));
        dos.rename("SYS:f.txt", "SYS:g.txt")
            .expect("a closed file can be renamed");
        let fh = addr_from_bptr(
            dos.open(&mut heap, &mut mem, "SYS:g.txt", MODE_OLDFILE)
                .expect("a closed file can be opened"),
        );
        assert!(dos.close(&mut heap, fh));
        dos.delete_file("SYS:g.txt")
            .expect("a closed file can be deleted");
    }

    #[test]
    fn lock_succeeds_while_the_file_is_open_with_a_shared_lock() {
        let tmp = TempDir::new("lockshared");
        fs::write(tmp.path().join("f.txt"), b"hi").unwrap();
        let mut heap = GuestHeap::new(0x1000, 0x4000);
        let mut mem = FlatMemory::new(0x4000);
        for mode in [MODE_OLDFILE, MODE_READWRITE] {
            let mut dos = DosState::new(Some(vfs_over(tmp.path())));
            dos.open(&mut heap, &mut mem, "SYS:f.txt", mode).unwrap();
            dos.lock(&mut heap, &mut mem, "SYS:f.txt", SHARED_LOCK)
                .expect("the file's lock is shared");
        }
    }

    #[test]
    fn lock_existing_dir_succeeds() {
        let tmp = TempDir::new("lockdir");
        fs::create_dir(tmp.path().join("sub")).unwrap();
        let mut heap = GuestHeap::new(0x1000, 0x4000);
        let mut mem = FlatMemory::new(0x4000);
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        let bptr = dos
            .lock(&mut heap, &mut mem, "SYS:sub", SHARED_LOCK)
            .expect("lock should succeed");
        assert_ne!(bptr, 0);
    }

    // --- issue #186: fl_Task, combine_lock_path, locate_object ---

    #[test]
    fn new_lock_populates_fl_task_with_the_fs_handler_port() {
        let tmp = TempDir::new("flTask");
        fs::write(tmp.path().join("f.txt"), b"hi").unwrap();
        let mut heap = GuestHeap::new(0x1000, 0x4000);
        let mut mem = FlatMemory::new(0x4000);
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        let bptr = dos
            .lock(&mut heap, &mut mem, "SYS:f.txt", SHARED_LOCK)
            .expect("lock should succeed");
        let addr = addr_from_bptr(bptr);
        let fl_task = mem.read_u32(addr.wrapping_add(FL_TASK_OFFSET));
        assert_ne!(fl_task, 0, "fl_Task should no longer be zeroed");
        let expected = dos
            .fs_port_addr(&mut heap, &mut mem)
            .expect("fs port should be allocatable");
        assert_eq!(fl_task, expected, "fl_Task should be the fs handler port");
    }

    #[test]
    fn locate_object_resolves_relative_to_a_parent_lock() {
        let tmp = TempDir::new("locateobj");
        fs::create_dir(tmp.path().join("sub")).unwrap();
        let mut heap = GuestHeap::new(0x1000, 0x4000);
        let mut mem = FlatMemory::new(0x4000);
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        let parent = dos
            .lock(&mut heap, &mut mem, "SYS:", SHARED_LOCK)
            .expect("lock SYS: should succeed");
        let child = dos
            .locate_object(
                &mut heap,
                &mut mem,
                addr_from_bptr(parent),
                "sub",
                SHARED_LOCK,
            )
            .expect("ACTION_LOCATE_OBJECT should resolve SYS:/sub");
        assert_ne!(child, 0);
        assert_eq!(
            dos.locks.get(&addr_from_bptr(child)).unwrap().host_path,
            tmp.path().join("sub")
        );
    }

    #[test]
    fn locate_object_with_empty_name_locks_the_same_object_as_the_parent() {
        let tmp = TempDir::new("locateobjempty");
        fs::write(tmp.path().join("f.txt"), b"hi").unwrap();
        let mut heap = GuestHeap::new(0x1000, 0x4000);
        let mut mem = FlatMemory::new(0x4000);
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        let parent = dos
            .lock(&mut heap, &mut mem, "SYS:f.txt", SHARED_LOCK)
            .expect("lock should succeed");
        let same = dos
            .locate_object(&mut heap, &mut mem, addr_from_bptr(parent), "", SHARED_LOCK)
            .expect("empty name should dup-lock the same object");
        assert_eq!(
            dos.locks.get(&addr_from_bptr(same)).unwrap().host_path,
            tmp.path().join("f.txt")
        );
    }

    #[test]
    fn locate_object_on_an_unknown_parent_lock_is_invalid_lock() {
        let tmp = TempDir::new("locateobjbad");
        let mut heap = GuestHeap::new(0x1000, 0x4000);
        let mut mem = FlatMemory::new(0x4000);
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        let err = dos
            .locate_object(&mut heap, &mut mem, 0x1234, "sub", SHARED_LOCK)
            .unwrap_err();
        assert_eq!(err, ERROR_INVALID_LOCK);
    }

    #[test]
    fn lock_missing_fails_with_object_not_found() {
        let tmp = TempDir::new("lockmissing");
        let mut heap = GuestHeap::new(0x1000, 0x4000);
        let mut mem = FlatMemory::new(0x4000);
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        let err = dos
            .lock(&mut heap, &mut mem, "SYS:nope.txt", SHARED_LOCK)
            .unwrap_err();
        assert_eq!(err, ERROR_OBJECT_NOT_FOUND);
    }

    #[test]
    fn unlock_frees_the_lock() {
        let tmp = TempDir::new("unlock");
        fs::write(tmp.path().join("f.txt"), b"hi").unwrap();
        let mut heap = GuestHeap::new(0x1000, 0x4000);
        let mut mem = FlatMemory::new(0x4000);
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        let bptr = dos
            .lock(&mut heap, &mut mem, "SYS:f.txt", SHARED_LOCK)
            .unwrap();
        let addr = addr_from_bptr(bptr);
        assert!(dos.locks.contains_key(&addr));
        dos.unlock(&mut heap, addr);
        assert!(!dos.locks.contains_key(&addr));
    }

    #[test]
    fn unlock_zero_is_a_no_op() {
        let mut heap = GuestHeap::new(0x1000, 0x4000);
        let mut dos = DosState::new(None);
        dos.unlock(&mut heap, 0); // shouldn't panic
    }

    #[test]
    fn dup_lock_works() {
        let tmp = TempDir::new("duplock");
        fs::write(tmp.path().join("f.txt"), b"hi").unwrap();
        let mut heap = GuestHeap::new(0x1000, 0x4000);
        let mut mem = FlatMemory::new(0x4000);
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        let bptr = dos
            .lock(&mut heap, &mut mem, "SYS:f.txt", EXCLUSIVE_LOCK)
            .unwrap();
        let addr = addr_from_bptr(bptr);
        let dup_bptr = dos.dup_lock(&mut heap, &mut mem, addr).unwrap();
        assert_ne!(dup_bptr, 0);
        assert_ne!(dup_bptr, bptr);
        let dup_addr = addr_from_bptr(dup_bptr);
        assert_eq!(
            dos.locks.get(&dup_addr).unwrap().host_path,
            dos.locks.get(&addr).unwrap().host_path
        );
        assert_eq!(dos.locks.get(&dup_addr).unwrap().access, SHARED_LOCK);
    }

    #[test]
    fn dup_lock_zero_is_zero() {
        let mut heap = GuestHeap::new(0x1000, 0x4000);
        let mut mem = FlatMemory::new(0x4000);
        let mut dos = DosState::new(None);
        assert_eq!(dos.dup_lock(&mut heap, &mut mem, 0).unwrap(), 0);
    }

    #[test]
    fn create_dir_makes_a_new_directory_and_locks_it_exclusively() {
        let tmp = TempDir::new("createdir");
        let mut heap = GuestHeap::new(0x1000, 0x4000);
        let mut mem = FlatMemory::new(0x4000);
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        let bptr = dos.create_dir(&mut heap, &mut mem, "SYS:newdir").unwrap();
        assert!(tmp.path().join("newdir").is_dir());
        let addr = addr_from_bptr(bptr);
        assert_eq!(dos.locks.get(&addr).unwrap().access, EXCLUSIVE_LOCK);
    }

    #[test]
    fn create_dir_existing_object_is_object_exists() {
        let tmp = TempDir::new("createdir-exists");
        fs::create_dir(tmp.path().join("already")).unwrap();
        let mut heap = GuestHeap::new(0x1000, 0x4000);
        let mut mem = FlatMemory::new(0x4000);
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        let err = dos
            .create_dir(&mut heap, &mut mem, "SYS:already")
            .unwrap_err();
        assert_eq!(err, crate::dosfile::ERROR_OBJECT_EXISTS);
    }

    #[test]
    fn create_dir_missing_parent_fails() {
        let tmp = TempDir::new("createdir-noparent");
        let mut heap = GuestHeap::new(0x1000, 0x4000);
        let mut mem = FlatMemory::new(0x4000);
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        assert!(
            dos.create_dir(&mut heap, &mut mem, "SYS:nope/newdir")
                .is_err()
        );
    }

    /// A host name that is not text is not listed (and cannot be looked up): the
    /// listing's names are all ones the guest can open. Only a host that allows
    /// such names (Linux) can make one; elsewhere this checks the ordinary file.
    #[test]
    #[cfg(unix)]
    fn a_host_name_that_is_not_text_is_left_out_of_a_listing() {
        use std::os::unix::ffi::OsStrExt;
        let tmp = TempDir::new("non-utf8");
        fs::write(tmp.path().join("ok.txt"), b"x").unwrap();
        let odd = tmp.path().join(std::ffi::OsStr::from_bytes(b"caf\xE9.txt"));
        let made = fs::write(&odd, b"x").is_ok();
        assert_eq!(sorted_dir_entries(tmp.path()).unwrap(), ["ok.txt"]);
        assert_eq!(
            crate::vfs::find_case_insensitive(tmp.path(), "caf\u{FFFD}.txt").unwrap(),
            None,
            "the replacement character names nothing (made: {made})"
        );
    }

    #[test]
    fn delete_file_removes_a_file() {
        let tmp = TempDir::new("deletefile");
        fs::write(tmp.path().join("f.txt"), b"hi").unwrap();
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        dos.delete_file("SYS:f.txt").unwrap();
        assert!(!tmp.path().join("f.txt").exists());
    }

    fn vfs_without_sidecars(root: &Path, names: &[&str]) -> Vfs {
        Vfs::new(VfsConfig {
            volumes: vec![("SYS".to_string(), root.to_path_buf())],
            cwd: "SYS:".to_string(),
            no_sidecars: names.iter().map(|n| n.to_string()).collect(),
            ..Default::default()
        })
        .expect("build vfs")
    }

    /// Where sidecars are off (`--no-sidecars`, issue #684) an existing `.uaem` is
    /// not read, a change of protection or comment succeeds and writes none, and
    /// `Delete` and `Rename` leave the one that is there alone. Under `*`, or a
    /// volume's name, and not elsewhere.
    #[test]
    fn no_sidecars_ignores_and_leaves_alone_the_uaem_files() {
        for names in [&["SYS"][..], &["*"][..]] {
            let tmp = TempDir::new("no-sidecars");
            let path = tmp.path().join("f.txt");
            fs::write(&path, b"hi").unwrap();
            let meta = crate::dosmeta::Meta {
                prot: 0x11,
                date: (0, 0, 0),
                comment: Some(b"note".to_vec()),
            };
            crate::dosmeta::write_sidecar(&path, &meta).unwrap();
            let sidecar = crate::dosmeta::sidecar_path(&path);

            let mut heap = GuestHeap::new(0x1000, 0x4000);
            let mut mem = FlatMemory::new(0x4000);
            let mut dos = DosState::new(Some(vfs_without_sidecars(tmp.path(), names)));
            let bptr = dos
                .lock(&mut heap, &mut mem, "SYS:f.txt", SHARED_LOCK)
                .unwrap();
            dos.examine(&mut mem, addr_from_bptr(bptr), 0x2000).unwrap();
            assert_eq!(
                mem.read_u32(0x2000 + FIB_PROTECTION_OFFSET),
                0,
                "{names:?}: the sidecar's protection is not read"
            );

            crate::dosprotect::set_protection(&dos, "SYS:f.txt", 0x2).expect("accepted");
            assert_eq!(
                crate::dosmeta::read_sidecar(&path),
                Some(meta.clone()),
                "{names:?}: and nothing is written"
            );

            dos.rename("SYS:f.txt", "SYS:g.txt").unwrap();
            assert!(sidecar.exists(), "{names:?}: rename leaves it where it was");
            dos.delete_file("SYS:g.txt").unwrap();
            assert!(sidecar.exists(), "{names:?}: delete leaves it too");
        }
    }

    /// A file renamed from a volume that keeps sidecars to one that does not
    /// takes its sidecar off the old name; the other way round leaves none.
    #[test]
    fn rename_between_a_sidecar_volume_and_one_without_drops_the_old_sidecar() {
        let on = TempDir::new("rename-on");
        let off = TempDir::new("rename-off");
        let path = on.path().join("f.txt");
        fs::write(&path, b"hi").unwrap();
        let meta = crate::dosmeta::Meta {
            prot: 0x11,
            date: (0, 0, 0),
            comment: None,
        };
        crate::dosmeta::write_sidecar(&path, &meta).unwrap();
        let vfs = Vfs::new(VfsConfig {
            volumes: vec![
                ("SYS".to_string(), on.path().to_path_buf()),
                ("WORK".to_string(), off.path().to_path_buf()),
            ],
            cwd: "SYS:".to_string(),
            no_sidecars: vec!["WORK".to_string()],
            ..Default::default()
        })
        .unwrap();
        let mut dos = DosState::new(Some(vfs));
        dos.rename("SYS:f.txt", "WORK:g.txt").unwrap();
        assert!(
            !crate::dosmeta::sidecar_path(&path).exists(),
            "not left behind"
        );
        assert!(!crate::dosmeta::sidecar_path(&off.path().join("g.txt")).exists());
    }

    #[test]
    fn no_sidecars_names_one_volume_and_leaves_another_alone() {
        let tmp = TempDir::new("no-sidecars-other");
        let other = TempDir::new("no-sidecars-other-vol");
        let path = other.path().join("f.txt");
        fs::write(&path, b"hi").unwrap();
        let vfs = Vfs::new(VfsConfig {
            volumes: vec![
                ("SYS".to_string(), tmp.path().to_path_buf()),
                ("WORK".to_string(), other.path().to_path_buf()),
            ],
            cwd: "SYS:".to_string(),
            no_sidecars: vec!["SYS".to_string()],
            ..Default::default()
        })
        .unwrap();
        assert!(!vfs.sidecars_enabled(&tmp.path().join("x")));
        assert!(vfs.sidecars_enabled(&path), "WORK keeps its sidecars");
    }

    #[test]
    fn delete_file_also_removes_the_uaem_sidecar() {
        let tmp = TempDir::new("deletefile-sidecar");
        let path = tmp.path().join("f.txt");
        fs::write(&path, b"hi").unwrap();
        crate::dosmeta::write_sidecar(
            &path,
            &crate::dosmeta::Meta {
                prot: 0x11,
                date: (0, 0, 0),
                comment: Some(b"note".to_vec()),
            },
        )
        .unwrap();
        assert!(crate::dosmeta::sidecar_path(&path).exists());

        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        dos.delete_file("SYS:f.txt").unwrap();

        assert!(!path.exists());
        assert!(
            !crate::dosmeta::sidecar_path(&path).exists(),
            "the sidecar should not be left behind as an orphan"
        );
    }

    #[test]
    fn delete_file_without_a_sidecar_still_succeeds() {
        let tmp = TempDir::new("deletefile-no-sidecar");
        fs::write(tmp.path().join("f.txt"), b"hi").unwrap();
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        dos.delete_file("SYS:f.txt").unwrap(); // must not fail trying to remove a nonexistent sidecar
    }

    #[test]
    fn delete_file_removes_an_empty_directory() {
        let tmp = TempDir::new("deletedir");
        fs::create_dir(tmp.path().join("empty")).unwrap();
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        dos.delete_file("SYS:empty").unwrap();
        assert!(!tmp.path().join("empty").exists());
    }

    #[test]
    fn delete_file_non_empty_directory_fails() {
        let tmp = TempDir::new("deletedir-nonempty");
        fs::create_dir(tmp.path().join("full")).unwrap();
        fs::write(tmp.path().join("full/f.txt"), b"hi").unwrap();
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        let err = dos.delete_file("SYS:full").unwrap_err();
        assert_eq!(err, crate::dosfile::ERROR_DIRECTORY_NOT_EMPTY);
        assert!(
            tmp.path().join("full").exists(),
            "should not have been removed"
        );
    }

    #[test]
    fn delete_file_missing_object_fails() {
        let tmp = TempDir::new("deletefile-missing");
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        let err = dos.delete_file("SYS:nope.txt").unwrap_err();
        assert_eq!(err, ERROR_OBJECT_NOT_FOUND);
    }

    #[test]
    fn rename_renames_a_file_in_place() {
        let tmp = TempDir::new("rename-inplace");
        fs::write(tmp.path().join("old.txt"), b"hi").unwrap();
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        dos.rename("SYS:old.txt", "SYS:new.txt").unwrap();
        assert!(!tmp.path().join("old.txt").exists());
        assert_eq!(fs::read(tmp.path().join("new.txt")).unwrap(), b"hi");
    }

    #[test]
    fn rename_also_relocates_the_uaem_sidecar() {
        let tmp = TempDir::new("rename-sidecar");
        let old_path = tmp.path().join("old.txt");
        let new_path = tmp.path().join("new.txt");
        fs::write(&old_path, b"hi").unwrap();
        let meta = crate::dosmeta::Meta {
            prot: 0x11,
            date: (0, 0, 0),
            comment: Some(b"note".to_vec()),
        };
        crate::dosmeta::write_sidecar(&old_path, &meta).unwrap();

        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        dos.rename("SYS:old.txt", "SYS:new.txt").unwrap();

        assert!(
            !crate::dosmeta::sidecar_path(&old_path).exists(),
            "the old sidecar should not be left behind as an orphan"
        );
        let read_back =
            crate::dosmeta::read_sidecar(&new_path).expect("sidecar should follow the rename");
        assert_eq!(read_back, meta);
    }

    #[test]
    fn rename_without_a_sidecar_still_succeeds() {
        let tmp = TempDir::new("rename-no-sidecar");
        fs::write(tmp.path().join("old.txt"), b"hi").unwrap();
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        dos.rename("SYS:old.txt", "SYS:new.txt").unwrap(); // must not fail trying to move a nonexistent sidecar
    }

    #[test]
    fn rename_relocates_into_another_directory() {
        let tmp = TempDir::new("rename-relocate");
        fs::create_dir(tmp.path().join("dest")).unwrap();
        fs::write(tmp.path().join("f.txt"), b"hi").unwrap();
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        dos.rename("SYS:f.txt", "SYS:dest/f.txt").unwrap();
        assert!(!tmp.path().join("f.txt").exists());
        assert_eq!(fs::read(tmp.path().join("dest/f.txt")).unwrap(), b"hi");
    }

    #[test]
    fn rename_target_already_exists_fails() {
        let tmp = TempDir::new("rename-exists");
        fs::write(tmp.path().join("a.txt"), b"a").unwrap();
        fs::write(tmp.path().join("b.txt"), b"b").unwrap();
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        let err = dos.rename("SYS:a.txt", "SYS:b.txt").unwrap_err();
        assert_eq!(err, crate::dosfile::ERROR_OBJECT_EXISTS);
        assert_eq!(fs::read(tmp.path().join("a.txt")).unwrap(), b"a");
        assert_eq!(fs::read(tmp.path().join("b.txt")).unwrap(), b"b");
    }

    #[test]
    fn rename_missing_source_fails() {
        let tmp = TempDir::new("rename-missing");
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        let err = dos.rename("SYS:nope.txt", "SYS:new.txt").unwrap_err();
        assert_eq!(err, ERROR_OBJECT_NOT_FOUND);
    }

    #[test]
    fn same_lock_identical_bptrs_is_lock_same() {
        let dos = DosState::new(None);
        assert_eq!(dos.same_lock(0, 0), LOCK_SAME);
        assert_eq!(dos.same_lock(0x100, 0x100), LOCK_SAME);
    }

    #[test]
    fn same_lock_two_locks_on_the_same_object_is_lock_same() {
        let tmp = TempDir::new("samelock-same");
        fs::write(tmp.path().join("f.txt"), b"hi").unwrap();
        let mut heap = GuestHeap::new(0x1000, 0x4000);
        let mut mem = FlatMemory::new(0x4000);
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        let b1 = dos
            .lock(&mut heap, &mut mem, "SYS:f.txt", SHARED_LOCK)
            .unwrap();
        let b2 = dos
            .lock(&mut heap, &mut mem, "SYS:f.txt", SHARED_LOCK)
            .unwrap();
        assert_eq!(
            dos.same_lock(addr_from_bptr(b1), addr_from_bptr(b2)),
            LOCK_SAME
        );
    }

    #[test]
    fn same_lock_two_locks_on_the_same_volume_is_lock_same_volume() {
        let tmp = TempDir::new("samelock-volume");
        fs::write(tmp.path().join("a.txt"), b"a").unwrap();
        fs::write(tmp.path().join("b.txt"), b"b").unwrap();
        let mut heap = GuestHeap::new(0x1000, 0x4000);
        let mut mem = FlatMemory::new(0x4000);
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        let b1 = dos
            .lock(&mut heap, &mut mem, "SYS:a.txt", SHARED_LOCK)
            .unwrap();
        let b2 = dos
            .lock(&mut heap, &mut mem, "SYS:b.txt", SHARED_LOCK)
            .unwrap();
        assert_eq!(
            dos.same_lock(addr_from_bptr(b1), addr_from_bptr(b2)),
            LOCK_SAME_VOLUME
        );
    }

    #[test]
    fn same_device_is_true_on_one_volume_and_false_for_unknown_locks() {
        let tmp = TempDir::new("samedevice");
        fs::write(tmp.path().join("a.txt"), b"a").unwrap();
        fs::write(tmp.path().join("b.txt"), b"b").unwrap();
        let mut heap = GuestHeap::new(0x1000, 0x4000);
        let mut mem = FlatMemory::new(0x4000);
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        let b1 = dos
            .lock(&mut heap, &mut mem, "SYS:a.txt", SHARED_LOCK)
            .unwrap();
        let b2 = dos
            .lock(&mut heap, &mut mem, "SYS:b.txt", SHARED_LOCK)
            .unwrap();
        let (a1, a2) = (addr_from_bptr(b1), addr_from_bptr(b2));
        assert!(dos.same_device(a1, a2), "two objects on one volume");
        assert!(dos.same_device(a1, a1), "one lock");
        assert!(!dos.same_device(a1, 0x1111), "an address that is no lock");
        assert!(!dos.same_device(0, a1), "NULL against a real lock");
    }

    #[test]
    fn same_lock_unknown_addresses_are_lock_different() {
        let dos = DosState::new(None);
        assert_eq!(dos.same_lock(0x1111, 0x2222), LOCK_DIFFERENT);
    }

    #[test]
    fn name_from_lock_zero_is_sys_colon() {
        let dos = DosState::new(None);
        assert_eq!(dos.name_from_lock(0).unwrap(), "SYS:");
    }

    #[test]
    fn name_from_lock_returns_the_locks_absolute_amiga_path() {
        let tmp = TempDir::new("namefromlock");
        fs::create_dir(tmp.path().join("work")).unwrap();
        let mut heap = GuestHeap::new(0x1000, 0x4000);
        let mut mem = FlatMemory::new(0x4000);
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        let bptr = dos.lock(&mut heap, &mut mem, "work", SHARED_LOCK).unwrap();
        let addr = addr_from_bptr(bptr);
        assert_eq!(dos.name_from_lock(addr).unwrap(), "SYS:work");
    }

    #[test]
    fn name_from_lock_and_fh_name_an_object_through_an_assign_from_its_volume() {
        let tmp = TempDir::new("namefromlock-assign");
        let (sys, ram) = (tmp.path().join("sys"), tmp.path().join("ram"));
        fs::create_dir_all(sys.join("work/sub")).unwrap();
        fs::write(sys.join("work/file.txt"), b"x").unwrap();
        fs::create_dir_all(ram.join("T")).unwrap();
        let mut heap = GuestHeap::new(0x1000, 0x8000);
        let mut mem = FlatMemory::new(0x8000);
        let vfs = Vfs::new(VfsConfig {
            volumes: vec![
                ("SYS".to_string(), sys.clone()),
                ("RAM".to_string(), ram.clone()),
            ],
            assigns: vec![
                ("MYDIR".to_string(), vec!["SYS:work".to_string()]),
                ("TMP".to_string(), vec!["RAM:T".to_string()]),
            ],
            auto_assign_root: None,
            cwd: "SYS:".to_string(),
            ..Default::default()
        })
        .expect("build vfs");
        let mut dos = DosState::new(Some(vfs));
        for (name, want) in [
            ("MYDIR:", "SYS:work"),
            ("MYDIR:sub", "SYS:work/sub"),
            ("MYDIR:file.txt", "SYS:work/file.txt"),
            ("TMP:", "RAM:T"),
        ] {
            let bptr = dos.lock(&mut heap, &mut mem, name, SHARED_LOCK).unwrap();
            assert_eq!(
                dos.name_from_lock(addr_from_bptr(bptr)).unwrap(),
                want,
                "{name}"
            );
        }
        let fh = dos
            .open(&mut heap, &mut mem, "MYDIR:file.txt", MODE_OLDFILE)
            .unwrap();
        assert_eq!(
            dos.name_from_fh(addr_from_bptr(fh)).unwrap(),
            "SYS:work/file.txt"
        );
    }

    /// A path that starts with a volume keeps it, also when another volume
    /// has the same host root.
    #[test]
    fn name_from_lock_keeps_the_volume_a_lock_was_taken_on() {
        let tmp = TempDir::new("namefromlock-two-volumes");
        fs::create_dir(tmp.path().join("work")).unwrap();
        let mut heap = GuestHeap::new(0x1000, 0x4000);
        let mut mem = FlatMemory::new(0x4000);
        let vfs = Vfs::new(VfsConfig {
            volumes: vec![
                ("SYS".to_string(), tmp.path().to_path_buf()),
                ("WORK".to_string(), tmp.path().to_path_buf()),
            ],
            auto_assign_root: None,
            cwd: "SYS:".to_string(),
            ..Default::default()
        })
        .expect("build vfs");
        let mut dos = DosState::new(Some(vfs));
        for name in ["SYS:work", "WORK:work"] {
            let bptr = dos.lock(&mut heap, &mut mem, name, SHARED_LOCK).unwrap();
            assert_eq!(dos.name_from_lock(addr_from_bptr(bptr)).unwrap(), name);
        }
    }

    /// An object outside every host volume, here a generated file reached
    /// through an assign, keeps the path it was locked with.
    #[test]
    fn name_from_lock_keeps_the_path_of_a_lock_outside_every_volume() {
        let tmp = TempDir::new("namefromlock-virtual");
        fs::create_dir_all(tmp.path().join("Devs")).unwrap();
        let generated =
            crate::vfs::write_virtual_files(&[("DEVS:AudioModes/VOLAMOS", b"mode".as_slice())])
                .unwrap();
        let vfs = Vfs::new(VfsConfig {
            volumes: vec![("SYS".to_string(), tmp.path().to_path_buf())],
            assigns: vec![("DEVS".to_string(), vec!["SYS:Devs".to_string()])],
            cwd: "SYS:".to_string(),
            virtual_files: generated.files.clone(),
            ..Default::default()
        })
        .expect("build vfs");
        let mut heap = GuestHeap::new(0x1000, 0x4000);
        let mut mem = FlatMemory::new(0x4000);
        let mut dos = DosState::new(Some(vfs));
        let bptr = dos
            .lock(&mut heap, &mut mem, "DEVS:AudioModes/VOLAMOS", SHARED_LOCK)
            .unwrap();
        assert_eq!(
            dos.name_from_lock(addr_from_bptr(bptr)).unwrap(),
            "DEVS:AudioModes/VOLAMOS"
        );
    }

    #[test]
    fn name_from_lock_invalid_lock_is_an_error() {
        let dos = DosState::new(None);
        let err = dos.name_from_lock(0x1234).unwrap_err();
        assert_eq!(err, ERROR_INVALID_LOCK);
    }

    /// A `DEVS:AudioModes` of the user's own is listed with the generated mode
    /// file in it (issue #629), through `Examine`/`ExNext`; a real entry of the same
    /// name wins, and the generated entry has its own data (size, name).
    #[test]
    fn a_listing_adds_the_runtimes_entries_the_host_does_not_have() {
        let tmp = TempDir::new("virtual-listing");
        fs::create_dir_all(tmp.path().join("Devs/AudioModes")).unwrap();
        fs::write(tmp.path().join("Devs/AudioModes/MINE"), b"mine").unwrap();
        let generated = crate::vfs::write_virtual_files(&[(
            "DEVS:AudioModes/VOLAMOS",
            b"generated".as_slice(),
        )])
        .unwrap();
        let vfs = Vfs::new(VfsConfig {
            volumes: vec![("SYS".to_string(), tmp.path().to_path_buf())],
            assigns: vec![("DEVS".to_string(), vec!["SYS:Devs".to_string()])],
            cwd: "SYS:".to_string(),
            virtual_files: generated.files.clone(),
            ..Default::default()
        })
        .expect("build vfs");
        let mut heap = GuestHeap::new(0x1000, 0x8000);
        let mut mem = FlatMemory::new(0x8000);
        let mut dos = DosState::new(Some(vfs));
        let list = |dos: &mut DosState, heap: &mut GuestHeap, mem: &mut FlatMemory| {
            let addr = addr_from_bptr(dos.lock(heap, mem, "DEVS:AudioModes", SHARED_LOCK).unwrap());
            let fib = 0x4000;
            dos.examine(mem, addr, fib).unwrap();
            let mut seen = Vec::new();
            while dos.ex_next(mem, addr, fib).is_ok() {
                seen.push((
                    String::from_utf8(read_c_string(mem, fib + FIB_FILENAME_OFFSET)).unwrap(),
                    mem.read_u32(fib + FIB_SIZE_OFFSET),
                ));
            }
            seen
        };
        assert_eq!(
            list(&mut dos, &mut heap, &mut mem),
            [("MINE".to_string(), 4), ("VOLAMOS".to_string(), 9)]
        );

        // A real VOLAMOS of the user's wins, and is not listed twice.
        fs::write(tmp.path().join("Devs/AudioModes/volamos"), b"theirs").unwrap();
        assert_eq!(
            list(&mut dos, &mut heap, &mut mem),
            [("MINE".to_string(), 4), ("volamos".to_string(), 6)]
        );
        let _ = fs::remove_dir_all(&generated.root);
    }

    #[test]
    fn examine_and_exnext_enumerate_directory_sorted() {
        let tmp = TempDir::new("examinedir");
        fs::create_dir(tmp.path().join("work")).unwrap();
        fs::write(tmp.path().join("work/b.txt"), b"bb").unwrap();
        fs::write(tmp.path().join("work/a.txt"), b"a").unwrap();
        fs::create_dir(tmp.path().join("work/c_dir")).unwrap();

        let mut heap = GuestHeap::new(0x1000, 0x8000);
        let mut mem = FlatMemory::new(0x8000);
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        let bptr = dos
            .lock(&mut heap, &mut mem, "SYS:work", SHARED_LOCK)
            .unwrap();
        let addr = addr_from_bptr(bptr);

        let fib_addr = 0x4000;
        dos.examine(&mut mem, addr, fib_addr).expect("examine dir");
        assert_eq!(
            mem.read_u32(fib_addr + FIB_DIRENTRYTYPE_OFFSET) as i32,
            ENTRY_TYPE_DIR
        );
        assert_eq!(read_c_string(&mem, fib_addr + FIB_FILENAME_OFFSET), b"work");

        // Sorted order: a.txt, b.txt, c_dir.
        dos.ex_next(&mut mem, addr, fib_addr).expect("first entry");
        assert_eq!(
            read_c_string(&mem, fib_addr + FIB_FILENAME_OFFSET),
            b"a.txt"
        );
        assert_eq!(mem.read_u32(fib_addr + FIB_SIZE_OFFSET), 1);
        assert_eq!(
            mem.read_u32(fib_addr + FIB_DIRENTRYTYPE_OFFSET) as i32,
            ENTRY_TYPE_FILE
        );

        dos.ex_next(&mut mem, addr, fib_addr).expect("second entry");
        assert_eq!(
            read_c_string(&mem, fib_addr + FIB_FILENAME_OFFSET),
            b"b.txt"
        );
        assert_eq!(mem.read_u32(fib_addr + FIB_SIZE_OFFSET), 2);

        dos.ex_next(&mut mem, addr, fib_addr).expect("third entry");
        assert_eq!(
            read_c_string(&mem, fib_addr + FIB_FILENAME_OFFSET),
            b"c_dir"
        );
        assert_eq!(
            mem.read_u32(fib_addr + FIB_DIRENTRYTYPE_OFFSET) as i32,
            ENTRY_TYPE_DIR
        );

        let err = dos.ex_next(&mut mem, addr, fib_addr).unwrap_err();
        assert_eq!(err, ERROR_NO_MORE_ENTRIES);
    }

    #[test]
    fn ex_next_hides_uaem_sidecar_files() {
        let tmp = TempDir::new("examinedir-uaem");
        fs::create_dir(tmp.path().join("work")).unwrap();
        fs::write(tmp.path().join("work/a.txt"), b"a").unwrap();
        fs::write(
            tmp.path().join("work/a.txt.uaem"),
            b"----rwed 1978-01-01 00:00:00.00\n",
        )
        .unwrap();

        let mut heap = GuestHeap::new(0x1000, 0x8000);
        let mut mem = FlatMemory::new(0x8000);
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        let bptr = dos
            .lock(&mut heap, &mut mem, "SYS:work", SHARED_LOCK)
            .unwrap();
        let addr = addr_from_bptr(bptr);

        let fib_addr = 0x4000;
        dos.examine(&mut mem, addr, fib_addr).expect("examine dir");
        dos.ex_next(&mut mem, addr, fib_addr)
            .expect("only real entry");
        assert_eq!(
            read_c_string(&mem, fib_addr + FIB_FILENAME_OFFSET),
            b"a.txt"
        );

        let err = dos.ex_next(&mut mem, addr, fib_addr).unwrap_err();
        assert_eq!(
            err, ERROR_NO_MORE_ENTRIES,
            "the .uaem sidecar should never appear"
        );
    }

    /// Sets `path`'s modification time to `unix_secs`, so a test can
    /// assert an exact `fib_Date` instead of "something recent".
    fn set_mtime(path: &Path, unix_secs: i64) {
        let times = [
            libc::timeval {
                tv_sec: unix_secs as libc::time_t,
                tv_usec: 0,
            }, // atime
            libc::timeval {
                tv_sec: unix_secs as libc::time_t,
                tv_usec: 0,
            }, // mtime
        ];
        let c_path = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: both pointers are valid for the call; `times` is a
        // two-element array as `utimes` requires.
        let rc = unsafe { libc::utimes(c_path.as_ptr(), times.as_ptr()) };
        assert_eq!(rc, 0, "utimes on {path:?}");
    }

    fn read_fib_date(mem: &FlatMemory, fib_addr: u32) -> (i32, i32, i32) {
        (
            mem.read_u32(fib_addr + FIB_DATE_OFFSET) as i32,
            mem.read_u32(fib_addr + FIB_DATE_OFFSET + 4) as i32,
            mem.read_u32(fib_addr + FIB_DATE_OFFSET + 8) as i32,
        )
    }

    #[test]
    fn examine_without_a_sidecar_reports_the_host_files_mtime() {
        // Issue #287: every file used to come back as 01-Jan-78
        // whatever its host mtime, so `make`, `List SINCE/UPTO` and a
        // libc `stat()` all saw them as equally ancient -- including
        // one the guest had just written. vamos has always reported
        // the real mtime here (amitools' `Lock.py` calls
        // `os.path.getmtime`), so this was also an unnoticed
        // divergence from the parity oracle: nothing in the fixture
        // corpus printed a date.
        const MTIME: i64 = 1_762_857_600; // 2025-11-11T08:00:00Z
        let tmp = TempDir::new("examine-mtime");
        let file = tmp.path().join("f.txt");
        fs::write(&file, b"hi").unwrap();
        set_mtime(&file, MTIME);

        let mut heap = GuestHeap::new(0x1000, 0x4000);
        let mut mem = FlatMemory::new(0x4000);
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        let bptr = dos
            .lock(&mut heap, &mut mem, "SYS:f.txt", SHARED_LOCK)
            .unwrap();
        let fib_addr = 0x2000;
        dos.examine(&mut mem, addr_from_bptr(bptr), fib_addr)
            .expect("examine file");

        let expected = crate::dosdate::datestamp_from_amiga_secs(
            crate::dosdate::unix_secs_to_amiga_local(MTIME),
            0,
        );
        assert_eq!(read_fib_date(&mem, fib_addr), expected);
        assert_ne!(
            read_fib_date(&mem, fib_addr),
            (0, 0, 0),
            "the whole point: not the epoch"
        );
    }

    #[test]
    fn a_sidecar_date_still_wins_over_the_host_mtime() {
        // SetFileDate records the guest's own answer in the sidecar, so
        // it outranks whatever the host thinks -- which is what keeps
        // `utime()` round-tripping (and keeps a checked-in sidecar
        // deterministic for a parity run).
        const MTIME: i64 = 1_762_857_600;
        let tmp = TempDir::new("examine-sidecar-date");
        let file = tmp.path().join("f.txt");
        fs::write(&file, b"hi").unwrap();
        set_mtime(&file, MTIME);
        crate::dosmeta::write_sidecar(
            &file,
            &crate::dosmeta::Meta {
                prot: 0,
                date: (1234, 56, 7),
                comment: None,
            },
        )
        .unwrap();

        let mut heap = GuestHeap::new(0x1000, 0x4000);
        let mut mem = FlatMemory::new(0x4000);
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        let bptr = dos
            .lock(&mut heap, &mut mem, "SYS:f.txt", SHARED_LOCK)
            .unwrap();
        let fib_addr = 0x2000;
        dos.examine(&mut mem, addr_from_bptr(bptr), fib_addr)
            .expect("examine file");
        assert_eq!(read_fib_date(&mem, fib_addr), (1234, 56, 7));
    }

    #[test]
    fn a_directory_entry_reports_its_own_mtime_through_exnext() {
        // ExNext goes through the same fill_fib, so the dates a
        // directory listing shows come from each entry's own file.
        const OLD: i64 = 1_000_000_000; // 2001
        const NEW: i64 = 1_762_857_600; // 2025
        let tmp = TempDir::new("exnext-mtime");
        fs::create_dir(tmp.path().join("d")).unwrap();
        fs::write(tmp.path().join("d/old.txt"), b"o").unwrap();
        fs::write(tmp.path().join("d/new.txt"), b"n").unwrap();
        set_mtime(&tmp.path().join("d/old.txt"), OLD);
        set_mtime(&tmp.path().join("d/new.txt"), NEW);

        let mut heap = GuestHeap::new(0x1000, 0x8000);
        let mut mem = FlatMemory::new(0x8000);
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        let bptr = dos.lock(&mut heap, &mut mem, "SYS:d", SHARED_LOCK).unwrap();
        let addr = addr_from_bptr(bptr);
        let fib_addr = 0x4000;
        dos.examine(&mut mem, addr, fib_addr).expect("examine dir");

        let mut seen = Vec::new();
        while dos.ex_next(&mut mem, addr, fib_addr).is_ok() {
            seen.push((
                read_c_string(&mem, fib_addr + FIB_FILENAME_OFFSET),
                read_fib_date(&mem, fib_addr).0,
            ));
        }
        let days = |secs| crate::dosdate::unix_secs_to_amiga_local(secs) / 86_400;
        assert_eq!(
            seen,
            vec![
                (b"new.txt".to_vec(), days(NEW) as i32),
                (b"old.txt".to_vec(), days(OLD) as i32),
            ],
            "each entry carries its own date, 24 years apart"
        );
    }

    #[test]
    fn examine_clears_the_owner_fields_of_a_reused_file_info_block() {
        let tmp = TempDir::new("examine-owner");
        fs::write(tmp.path().join("f.txt"), b"hi").unwrap();
        let mut heap = GuestHeap::new(0x1000, 0x4000);
        let mut mem = FlatMemory::new(0x4000);
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        let bptr = dos
            .lock(&mut heap, &mut mem, "SYS:f.txt", SHARED_LOCK)
            .unwrap();
        let fib_addr = 0x2000;
        mem.write_u32(fib_addr + FIB_OWNER_OFFSET, 0xDEAD_BEEF);
        dos.examine(&mut mem, addr_from_bptr(bptr), fib_addr)
            .expect("examine file");
        assert_eq!(mem.read_u32(fib_addr + FIB_OWNER_OFFSET), 0);
    }

    #[test]
    fn examine_reads_protection_and_comment_from_a_uaem_sidecar() {
        let tmp = TempDir::new("examine-uaem-meta");
        fs::write(tmp.path().join("f.txt"), b"hi").unwrap();
        crate::dosmeta::write_sidecar(
            &tmp.path().join("f.txt"),
            &crate::dosmeta::Meta {
                prot: 0x11,
                date: (0, 0, 0),
                comment: Some(b"a note".to_vec()),
            },
        )
        .unwrap();

        let mut heap = GuestHeap::new(0x1000, 0x4000);
        let mut mem = FlatMemory::new(0x4000);
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        let bptr = dos
            .lock(&mut heap, &mut mem, "SYS:f.txt", SHARED_LOCK)
            .unwrap();
        let addr = addr_from_bptr(bptr);

        let fib_addr = 0x2000;
        dos.examine(&mut mem, addr, fib_addr).expect("examine file");
        assert_eq!(mem.read_u32(fib_addr + FIB_PROTECTION_OFFSET), 0x11);
        assert_eq!(
            read_c_string(&mem, fib_addr + FIB_COMMENT_OFFSET),
            b"a note"
        );
    }

    #[test]
    fn examine_and_exnext_give_each_entry_its_own_disk_key() {
        let tmp = TempDir::new("examine-diskkey");
        fs::create_dir(tmp.path().join("work")).unwrap();
        fs::write(tmp.path().join("work/a.txt"), b"a").unwrap();
        fs::write(tmp.path().join("work/b.txt"), b"b").unwrap();
        fs::create_dir(tmp.path().join("work/c_dir")).unwrap();

        let mut heap = GuestHeap::new(0x1000, 0x8000);
        let mut mem = FlatMemory::new(0x8000);
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        let fib_addr = 0x4000;
        let mut examine = |path: &str| {
            let bptr = dos.lock(&mut heap, &mut mem, path, SHARED_LOCK).unwrap();
            dos.examine(&mut mem, addr_from_bptr(bptr), fib_addr)
                .expect("examine");
            mem.read_u32(fib_addr + FIB_DISKKEY_OFFSET)
        };
        let keys = [
            examine("SYS:work"),
            examine("SYS:work/a.txt"),
            examine("SYS:work/b.txt"),
            examine("SYS:work/c_dir"),
        ];
        assert!(keys.iter().all(|&k| k != 0), "{keys:?}");
        for (i, k) in keys.iter().enumerate() {
            assert!(!keys[i + 1..].contains(k), "{keys:?}");
        }
        assert_eq!(examine("SYS:work/a.txt"), keys[1]);

        // ExNext gives an entry the key Examine gives it.
        let bptr = dos
            .lock(&mut heap, &mut mem, "SYS:work", SHARED_LOCK)
            .unwrap();
        let addr = addr_from_bptr(bptr);
        dos.examine(&mut mem, addr, fib_addr).expect("examine dir");
        dos.ex_next(&mut mem, addr, fib_addr).expect("first entry");
        assert_eq!(mem.read_u32(fib_addr + FIB_DISKKEY_OFFSET), keys[1]);
    }

    #[test]
    fn examine_on_file_gives_negative_type_and_size() {
        let tmp = TempDir::new("examinefile");
        fs::write(tmp.path().join("f.txt"), b"hello").unwrap();
        let mut heap = GuestHeap::new(0x1000, 0x4000);
        let mut mem = FlatMemory::new(0x4000);
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        let bptr = dos
            .lock(&mut heap, &mut mem, "SYS:f.txt", SHARED_LOCK)
            .unwrap();
        let addr = addr_from_bptr(bptr);

        let fib_addr = 0x2000;
        dos.examine(&mut mem, addr, fib_addr).expect("examine file");
        assert_eq!(
            mem.read_u32(fib_addr + FIB_DIRENTRYTYPE_OFFSET) as i32,
            ENTRY_TYPE_FILE
        );
        assert_eq!(mem.read_u32(fib_addr + FIB_SIZE_OFFSET), 5);
        assert_eq!(
            read_c_string(&mem, fib_addr + FIB_FILENAME_OFFSET),
            b"f.txt"
        );

        let err = dos.ex_next(&mut mem, addr, fib_addr).unwrap_err();
        assert_eq!(err, ERROR_OBJECT_WRONG_TYPE);
    }

    // --- ExamineFH / DupLockFromFH / ParentOfFH (issue #156 follow-up) ---

    #[test]
    fn examine_fh_matches_examine_on_the_same_file() {
        let tmp = TempDir::new("examinefh");
        fs::write(tmp.path().join("f.txt"), b"hello").unwrap();
        let mut heap = GuestHeap::new(0x1000, 0x4000);
        let mut mem = FlatMemory::new(0x4000);
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        let fh_bptr = dos
            .open(
                &mut heap,
                &mut mem,
                "SYS:f.txt",
                crate::dosfile::MODE_OLDFILE,
            )
            .expect("open should succeed");
        let fh_addr = addr_from_bptr(fh_bptr);

        let fib_addr = 0x2000;
        dos.examine_fh(&mut mem, fh_addr, fib_addr)
            .expect("examine_fh should succeed");
        assert_eq!(
            mem.read_u32(fib_addr + FIB_DIRENTRYTYPE_OFFSET) as i32,
            ENTRY_TYPE_FILE
        );
        assert_eq!(mem.read_u32(fib_addr + FIB_SIZE_OFFSET), 5);
        assert_eq!(
            read_c_string(&mem, fib_addr + FIB_FILENAME_OFFSET),
            b"f.txt"
        );
    }

    #[test]
    fn examine_fh_on_an_unknown_handle_is_an_invalid_lock() {
        let mut mem = FlatMemory::new(0x4000);
        let mut dos = DosState::new(None);
        let err = dos.examine_fh(&mut mem, 0x1234, 0x2000).unwrap_err();
        assert_eq!(err, ERROR_INVALID_LOCK);
    }

    #[test]
    fn examine_fh_on_the_output_default_handle_is_an_invalid_lock() {
        let mut heap = GuestHeap::new(0x1000, 0x4000);
        let mut mem = FlatMemory::new(0x4000);
        let mut dos = DosState::new(None);
        let addr = dos.output_addr(&mut heap, &mut mem).unwrap();
        let err = dos.examine_fh(&mut mem, addr, 0x2000).unwrap_err();
        assert_eq!(err, ERROR_INVALID_LOCK);
    }

    #[test]
    fn dup_lock_from_fh_gets_a_shared_lock_on_the_same_path() {
        let tmp = TempDir::new("duplockfromfh");
        fs::write(tmp.path().join("f.txt"), b"hi").unwrap();
        let mut heap = GuestHeap::new(0x1000, 0x4000);
        let mut mem = FlatMemory::new(0x4000);
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        let fh_bptr = dos
            .open(
                &mut heap,
                &mut mem,
                "SYS:f.txt",
                crate::dosfile::MODE_OLDFILE,
            )
            .unwrap();
        let fh_addr = addr_from_bptr(fh_bptr);

        let lock_bptr = dos.dup_lock_from_fh(&mut heap, &mut mem, fh_addr);
        assert_ne!(lock_bptr, 0);
        let lock_addr = addr_from_bptr(lock_bptr);
        let entry = dos.locks.get(&lock_addr).expect("lock should be recorded");
        assert_eq!(entry.amiga_path, "SYS:f.txt");
        assert_eq!(entry.access, SHARED_LOCK);
    }

    #[test]
    fn dup_lock_from_fh_on_an_unknown_handle_is_zero() {
        let mut heap = GuestHeap::new(0x1000, 0x4000);
        let mut mem = FlatMemory::new(0x4000);
        let mut dos = DosState::new(None);
        assert_eq!(dos.dup_lock_from_fh(&mut heap, &mut mem, 0x1234), 0);
    }

    #[test]
    fn parent_of_fh_matches_parent_dir_on_the_same_file() {
        let tmp = TempDir::new("parentoffh");
        fs::create_dir_all(tmp.path().join("a")).unwrap();
        fs::write(tmp.path().join("a/f.txt"), b"hi").unwrap();
        let mut heap = GuestHeap::new(0x1000, 0x8000);
        let mut mem = FlatMemory::new(0x8000);
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        let fh_bptr = dos
            .open(
                &mut heap,
                &mut mem,
                "SYS:a/f.txt",
                crate::dosfile::MODE_OLDFILE,
            )
            .unwrap();
        let fh_addr = addr_from_bptr(fh_bptr);

        let parent_bptr = dos.parent_of_fh(&mut heap, &mut mem, fh_addr);
        assert_ne!(parent_bptr, 0);
        let parent_addr = addr_from_bptr(parent_bptr);
        assert_eq!(dos.locks.get(&parent_addr).unwrap().amiga_path, "SYS:a");
    }

    #[test]
    fn parent_of_fh_on_a_file_directly_in_the_volume_root_is_the_root_itself() {
        // "SYS:f.txt"'s parent is the volume root "SYS:" -- not "no
        // parent" (that case is locking "SYS:" itself, same as
        // parent_dir_walks_up_and_stops_at_root covers for a plain
        // lock).
        let tmp = TempDir::new("parentoffh-root");
        fs::write(tmp.path().join("f.txt"), b"hi").unwrap();
        let mut heap = GuestHeap::new(0x1000, 0x4000);
        let mut mem = FlatMemory::new(0x4000);
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        let fh_bptr = dos
            .open(
                &mut heap,
                &mut mem,
                "SYS:f.txt",
                crate::dosfile::MODE_OLDFILE,
            )
            .unwrap();
        let fh_addr = addr_from_bptr(fh_bptr);

        let parent_bptr = dos.parent_of_fh(&mut heap, &mut mem, fh_addr);
        assert_ne!(parent_bptr, 0);
        let parent_addr = addr_from_bptr(parent_bptr);
        assert_eq!(dos.locks.get(&parent_addr).unwrap().amiga_path, "SYS:");
    }

    #[test]
    fn parent_of_fh_on_an_unknown_handle_is_zero() {
        let mut heap = GuestHeap::new(0x1000, 0x4000);
        let mut mem = FlatMemory::new(0x4000);
        let mut dos = DosState::new(None);
        assert_eq!(dos.parent_of_fh(&mut heap, &mut mem, 0x1234), 0);
    }

    // --- GetCurrentDirName ---

    #[test]
    fn current_dir_name_reports_the_vfs_cwd() {
        let tmp = TempDir::new("getcurrentdirname");
        let dos = DosState::new(Some(vfs_over(tmp.path())));
        assert_eq!(dos.current_dir_name().unwrap(), "SYS:");
    }

    #[test]
    fn current_dir_name_without_a_vfs_is_object_wrong_type() {
        let dos = DosState::new(None);
        assert_eq!(
            dos.current_dir_name().unwrap_err(),
            crate::dosfile::ERROR_OBJECT_WRONG_TYPE
        );
    }

    // --- ChangeMode (issue #159) ---

    #[test]
    fn change_mode_on_a_lock_reports_success_and_records_the_new_access() {
        let tmp = TempDir::new("changemode-lock");
        fs::write(tmp.path().join("f.txt"), b"hi").unwrap();
        let mut heap = GuestHeap::new(0x1000, 0x4000);
        let mut mem = FlatMemory::new(0x4000);
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        let bptr = dos
            .lock(&mut heap, &mut mem, "SYS:f.txt", SHARED_LOCK)
            .unwrap();
        let addr = addr_from_bptr(bptr);

        assert!(dos.change_mode(CHANGE_LOCK, addr, EXCLUSIVE_LOCK));
        assert_eq!(dos.locks.get(&addr).unwrap().access, EXCLUSIVE_LOCK);
    }

    #[test]
    fn change_mode_on_an_unknown_lock_is_false() {
        let mut dos = DosState::new(None);
        assert!(!dos.change_mode(CHANGE_LOCK, 0x1234, EXCLUSIVE_LOCK));
    }

    #[test]
    fn change_mode_on_an_open_filehandle_reports_success() {
        let tmp = TempDir::new("changemode-fh");
        fs::write(tmp.path().join("f.txt"), b"hi").unwrap();
        let mut heap = GuestHeap::new(0x1000, 0x4000);
        let mut mem = FlatMemory::new(0x4000);
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        let fh_bptr = dos
            .open(
                &mut heap,
                &mut mem,
                "SYS:f.txt",
                crate::dosfile::MODE_OLDFILE,
            )
            .unwrap();
        let fh_addr = addr_from_bptr(fh_bptr);

        assert!(dos.change_mode(CHANGE_FH, fh_addr, SHARED_LOCK));
    }

    #[test]
    fn change_mode_on_a_filehandle_decides_whether_its_file_can_be_locked() {
        let tmp = TempDir::new("changemode-fh-lock");
        let mut heap = GuestHeap::new(0x1000, 0x4000);
        let mut mem = FlatMemory::new(0x4000);
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        let fh = addr_from_bptr(
            dos.open(&mut heap, &mut mem, "SYS:f.txt", MODE_NEWFILE)
                .unwrap(),
        );

        // Each mode, and whether Lock() then succeeds.
        for (mode, locks) in [
            (SHARED_LOCK, true),
            (EXCLUSIVE_LOCK, false),
            (MODE_OLDFILE, true),
            (MODE_NEWFILE, true),
            (MODE_READWRITE, true),
            (EXCLUSIVE_LOCK, false),
            (0, true),
        ] {
            assert!(dos.change_mode(CHANGE_FH, fh, mode), "{mode}");
            let lock = dos.lock(&mut heap, &mut mem, "SYS:f.txt", SHARED_LOCK);
            assert_eq!(lock.is_ok(), locks, "{mode}");
            if let Ok(lock) = lock {
                dos.unlock(&mut heap, addr_from_bptr(lock));
            }
        }
    }

    #[test]
    fn change_mode_on_an_unknown_filehandle_is_false() {
        let mut dos = DosState::new(None);
        assert!(!dos.change_mode(CHANGE_FH, 0x1234, SHARED_LOCK));
    }

    #[test]
    fn change_mode_with_an_invalid_type_is_false() {
        let tmp = TempDir::new("changemode-badtype");
        fs::write(tmp.path().join("f.txt"), b"hi").unwrap();
        let mut heap = GuestHeap::new(0x1000, 0x4000);
        let mut mem = FlatMemory::new(0x4000);
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        let bptr = dos
            .lock(&mut heap, &mut mem, "SYS:f.txt", SHARED_LOCK)
            .unwrap();
        let addr = addr_from_bptr(bptr);

        assert!(!dos.change_mode(2, addr, EXCLUSIVE_LOCK));
    }

    // --- MakeLink / ReadLink (issue #160) ---

    #[test]
    fn make_link_hard_creates_a_real_hard_link() {
        let tmp = TempDir::new("makelink-hard");
        fs::write(tmp.path().join("orig.txt"), b"hello").unwrap();
        let mut heap = GuestHeap::new(0x1000, 0x4000);
        let mut mem = FlatMemory::new(0x4000);
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        let lock_bptr = dos
            .lock(&mut heap, &mut mem, "SYS:orig.txt", SHARED_LOCK)
            .unwrap();
        let lock_addr = addr_from_bptr(lock_bptr);

        dos.make_link_hard("SYS:link.txt", lock_addr)
            .expect("hard link should succeed");
        assert_eq!(fs::read(tmp.path().join("link.txt")).unwrap(), b"hello");
    }

    #[test]
    fn make_link_hard_on_an_existing_name_is_object_exists() {
        let tmp = TempDir::new("makelink-hard-exists");
        fs::write(tmp.path().join("orig.txt"), b"hello").unwrap();
        fs::write(tmp.path().join("link.txt"), b"already here").unwrap();
        let mut heap = GuestHeap::new(0x1000, 0x4000);
        let mut mem = FlatMemory::new(0x4000);
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        let lock_bptr = dos
            .lock(&mut heap, &mut mem, "SYS:orig.txt", SHARED_LOCK)
            .unwrap();
        let lock_addr = addr_from_bptr(lock_bptr);

        let err = dos
            .make_link_hard("SYS:link.txt", lock_addr)
            .expect_err("should fail: link.txt already exists");
        assert_eq!(err, crate::dosfile::ERROR_OBJECT_EXISTS);
    }

    #[test]
    fn make_link_hard_on_an_unknown_lock_is_invalid_lock() {
        let tmp = TempDir::new("makelink-hard-badlock");
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        let err = dos
            .make_link_hard("SYS:link.txt", 0x1234)
            .expect_err("should fail: unknown dest lock");
        assert_eq!(err, ERROR_INVALID_LOCK);
    }

    #[test]
    #[cfg(unix)]
    fn make_link_soft_creates_a_real_symlink_to_an_existing_target() {
        let tmp = TempDir::new("makelink-soft");
        fs::write(tmp.path().join("orig.txt"), b"hello").unwrap();
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));

        dos.make_link_soft("SYS:link.txt", "SYS:orig.txt")
            .expect("soft link should succeed");
        let link_path = tmp.path().join("link.txt");
        assert!(
            fs::symlink_metadata(&link_path)
                .unwrap()
                .file_type()
                .is_symlink(),
            "link.txt should be a real host symlink"
        );
        assert_eq!(fs::read(&link_path).unwrap(), b"hello");
    }

    #[test]
    #[cfg(unix)]
    fn make_link_refuses_a_name_that_is_a_sidecar() {
        let tmp = TempDir::new("makelink-sidecar");
        fs::write(tmp.path().join("orig.txt"), b"hello").unwrap();
        let mut heap = GuestHeap::new(0x1000, 0x4000);
        let mut mem = FlatMemory::new(0x4000);
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        assert_eq!(
            dos.make_link_soft("SYS:foo.uaem", "SYS:orig.txt"),
            Err(crate::dosfile::ERROR_INVALID_COMPONENT_NAME)
        );
        let lock = dos
            .lock(&mut heap, &mut mem, "SYS:orig.txt", SHARED_LOCK)
            .unwrap();
        assert_eq!(
            dos.make_link_hard("SYS:foo.uaem", addr_from_bptr(lock)),
            Err(crate::dosfile::ERROR_INVALID_COMPONENT_NAME)
        );
        assert!(!tmp.path().join("foo.uaem").exists());
    }

    #[test]
    #[cfg(unix)]
    fn rename_refuses_a_sidecar_name_in_any_case() {
        let tmp = TempDir::new("rename-sidecar");
        fs::write(tmp.path().join("a.txt"), b"x").unwrap();
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        for name in ["SYS:b.uaem", "SYS:b.UAEM"] {
            assert_eq!(
                dos.rename("SYS:a.txt", name),
                Err(crate::dosfile::ERROR_INVALID_COMPONENT_NAME)
            );
        }
        assert!(tmp.path().join("a.txt").exists());
    }

    #[test]
    fn the_root_of_a_volume_cannot_be_deleted_or_renamed() {
        let tmp = TempDir::new("volume-root-ops");
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        assert_eq!(dos.delete_file("SYS:"), Err(ERROR_OBJECT_WRONG_TYPE));
        assert_eq!(
            dos.rename("SYS:", "SYS:other"),
            Err(ERROR_OBJECT_WRONG_TYPE)
        );
        assert!(tmp.path().is_dir());
    }

    #[test]
    #[cfg(unix)]
    fn make_link_soft_to_a_not_yet_existing_target_succeeds() {
        // Real soft-link targets are resolved lazily -- MakeLink itself
        // must not require the target to exist yet.
        let tmp = TempDir::new("makelink-soft-lazy");
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));

        dos.make_link_soft("SYS:link.txt", "SYS:not_there_yet.txt")
            .expect("soft link to a not-yet-existing target should succeed");
        let link_path = tmp.path().join("link.txt");
        assert!(
            fs::symlink_metadata(&link_path)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(
            !link_path.exists(),
            "following the dangling symlink should fail (target doesn't exist)"
        );
    }

    #[test]
    fn make_link_soft_on_an_existing_name_is_object_exists() {
        let tmp = TempDir::new("makelink-soft-exists");
        fs::write(tmp.path().join("orig.txt"), b"hello").unwrap();
        fs::write(tmp.path().join("link.txt"), b"already here").unwrap();
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));

        let err = dos
            .make_link_soft("SYS:link.txt", "SYS:orig.txt")
            .expect_err("should fail: link.txt already exists");
        assert_eq!(err, crate::dosfile::ERROR_OBJECT_EXISTS);
    }

    #[test]
    #[cfg(not(unix))]
    fn make_link_soft_on_a_non_unix_build_is_a_clean_io_error() {
        let tmp = TempDir::new("makelink-soft-nonunix");
        fs::write(tmp.path().join("orig.txt"), b"hello").unwrap();
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));

        let err = dos
            .make_link_soft("SYS:link.txt", "SYS:orig.txt")
            .expect_err("soft links are unsupported on this build");
        assert_eq!(err, crate::dosfile::ERROR_ACTION_NOT_KNOWN);
    }

    #[test]
    #[cfg(unix)]
    fn make_link_soft_cannot_point_above_the_volume_root_358() {
        let tmp = TempDir::new("makelink-escape");
        let vol = tmp.path().join("vol");
        fs::create_dir_all(&vol).unwrap();
        let mut dos = DosState::new(Some(vfs_over(&vol)));

        assert!(dos.make_link_soft("SYS:esc", "SYS:..").is_err());
        assert!(dos.make_link_soft("SYS:esc", "SYS:.").is_err());
        assert!(
            fs::symlink_metadata(vol.join("esc")).is_err(),
            "no symlink may have been created"
        );
    }

    #[test]
    #[cfg(unix)]
    fn read_link_ignores_absolute_and_parent_relative_paths_358() {
        let tmp = TempDir::new("readlink-escape");
        let vol = tmp.path().join("vol");
        fs::create_dir_all(&vol).unwrap();
        std::os::unix::fs::symlink("/etc/hosts", tmp.path().join("outside")).unwrap();
        let mut heap = GuestHeap::new(0x1000, 0x4000);
        let mut mem = FlatMemory::new(0x4000);
        let mut dos = DosState::new(Some(vfs_over(&vol)));
        let dir = addr_from_bptr(dos.lock(&mut heap, &mut mem, "SYS:", SHARED_LOCK).unwrap());

        let abs = tmp.path().join("outside");
        for bad in [abs.to_str().unwrap(), "../outside", "..", "SYS:x"] {
            assert_eq!(
                dos.read_link(dir, bad).unwrap_err(),
                crate::dosfile::ERROR_OBJECT_NOT_FOUND,
                "{bad}"
            );
        }
    }

    #[test]
    #[cfg(unix)]
    fn delete_file_removes_a_symlink_itself_358() {
        let tmp = TempDir::new("delete-symlink");
        fs::create_dir(tmp.path().join("realdir")).unwrap();
        fs::write(tmp.path().join("realdir").join("f"), b"x").unwrap();
        std::os::unix::fs::symlink(tmp.path().join("realdir"), tmp.path().join("dirlink")).unwrap();
        std::os::unix::fs::symlink(tmp.path().join("nowhere"), tmp.path().join("dangling"))
            .unwrap();
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));

        dos.delete_file("SYS:dirlink").expect("link to a directory");
        dos.delete_file("SYS:dangling").expect("dangling link");
        assert!(fs::symlink_metadata(tmp.path().join("dirlink")).is_err());
        assert!(fs::symlink_metadata(tmp.path().join("dangling")).is_err());
        assert!(
            tmp.path().join("realdir").join("f").exists(),
            "the link's target must be untouched"
        );
    }

    #[test]
    #[cfg(unix)]
    fn read_link_reports_a_real_symlinks_raw_target() {
        use std::os::unix::ffi::OsStringExt;
        let tmp = TempDir::new("readlink-ok");
        fs::write(tmp.path().join("orig.txt"), b"hello").unwrap();
        let mut heap = GuestHeap::new(0x1000, 0x4000);
        let mut mem = FlatMemory::new(0x4000);
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        dos.make_link_soft("SYS:link.txt", "SYS:orig.txt").unwrap();
        let dir_bptr = dos.lock(&mut heap, &mut mem, "SYS:", SHARED_LOCK).unwrap();
        let dir_addr = addr_from_bptr(dir_bptr);

        let target = dos
            .read_link(dir_addr, "link.txt")
            .expect("read_link should succeed on a real symlink");
        assert_eq!(target, b"SYS:orig.txt", "the Amiga name, not the host path");

        // A target that does not exist (yet) is named the same way, and so is
        // one in a subdirectory, or one that is itself a link.
        fs::create_dir(tmp.path().join("sub")).unwrap();
        dos.make_link_soft("SYS:gone.lnk", "SYS:missing.txt")
            .unwrap();
        dos.make_link_soft("SYS:deep.lnk", "SYS:sub/x.txt").unwrap();
        dos.make_link_soft("SYS:chain.lnk", "SYS:link.txt").unwrap();
        for (link, want) in [
            ("gone.lnk", "SYS:missing.txt"),
            ("deep.lnk", "SYS:sub/x.txt"),
            ("chain.lnk", "SYS:link.txt"),
        ] {
            assert_eq!(
                dos.read_link(dir_addr, link).unwrap(),
                want.as_bytes(),
                "{link}"
            );
        }

        // A link made outside volamos, to somewhere in no volume: as stored.
        let outside = TempDir::new("readlink-outside");
        std::os::unix::fs::symlink(outside.path(), tmp.path().join("far")).unwrap();
        assert_eq!(
            dos.read_link(dir_addr, "far").unwrap(),
            outside.path().to_path_buf().into_os_string().into_vec()
        );
    }

    #[test]
    fn read_link_on_a_plain_file_is_object_wrong_type() {
        let tmp = TempDir::new("readlink-notlink");
        fs::write(tmp.path().join("f.txt"), b"hi").unwrap();
        let mut heap = GuestHeap::new(0x1000, 0x4000);
        let mut mem = FlatMemory::new(0x4000);
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        let dir_bptr = dos.lock(&mut heap, &mut mem, "SYS:", SHARED_LOCK).unwrap();
        let dir_addr = addr_from_bptr(dir_bptr);

        let err = dos
            .read_link(dir_addr, "f.txt")
            .expect_err("a plain file is not a symlink");
        assert_eq!(err, ERROR_OBJECT_WRONG_TYPE);
    }

    #[test]
    fn read_link_on_an_unknown_lock_is_invalid_lock() {
        let dos = DosState::new(None);
        let err = dos
            .read_link(0x1234, "foo")
            .expect_err("should fail: unknown lock");
        assert_eq!(err, ERROR_INVALID_LOCK);
    }

    #[test]
    fn read_link_on_a_missing_object_is_a_mapped_io_error() {
        let tmp = TempDir::new("readlink-missing");
        let mut heap = GuestHeap::new(0x1000, 0x4000);
        let mut mem = FlatMemory::new(0x4000);
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        let dir_bptr = dos.lock(&mut heap, &mut mem, "SYS:", SHARED_LOCK).unwrap();
        let dir_addr = addr_from_bptr(dir_bptr);

        let err = dos
            .read_link(dir_addr, "nope.txt")
            .expect_err("should fail: nope.txt doesn't exist");
        assert_eq!(err, crate::dosfile::ERROR_OBJECT_NOT_FOUND);
    }

    #[test]
    fn parent_dir_walks_up_and_stops_at_root() {
        let tmp = TempDir::new("parentdir");
        fs::create_dir_all(tmp.path().join("a/b")).unwrap();
        let mut heap = GuestHeap::new(0x1000, 0x8000);
        let mut mem = FlatMemory::new(0x8000);
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));

        let bptr = dos
            .lock(&mut heap, &mut mem, "SYS:a/b", SHARED_LOCK)
            .unwrap();
        let addr = addr_from_bptr(bptr);

        let parent_bptr = dos.parent_dir(&mut heap, &mut mem, addr).unwrap();
        assert_ne!(parent_bptr, 0);
        let parent_addr = addr_from_bptr(parent_bptr);
        assert_eq!(dos.locks.get(&parent_addr).unwrap().amiga_path, "SYS:a");

        let root_bptr = dos.parent_dir(&mut heap, &mut mem, parent_addr).unwrap();
        assert_ne!(root_bptr, 0);
        let root_addr = addr_from_bptr(root_bptr);
        assert_eq!(dos.locks.get(&root_addr).unwrap().amiga_path, "SYS:");

        // At the volume root: no parent, 0 with no error.
        let none_bptr = dos.parent_dir(&mut heap, &mut mem, root_addr).unwrap();
        assert_eq!(none_bptr, 0);
    }

    #[test]
    fn current_dir_changes_relative_resolution_and_returns_previous() {
        let tmp = TempDir::new("currentdir");
        fs::create_dir(tmp.path().join("work")).unwrap();
        fs::write(tmp.path().join("work/inner.txt"), b"x").unwrap();
        let mut heap = GuestHeap::new(0x1000, 0x8000);
        let mut mem = FlatMemory::new(0x8000);
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));

        // Before any CurrentDir call, relative resolution is against the
        // initial cwd (SYS:), so a bare relative name doesn't find
        // work/inner.txt.
        assert!(
            dos.lock(&mut heap, &mut mem, "inner.txt", SHARED_LOCK)
                .is_err()
        );

        let work_bptr = dos
            .lock(&mut heap, &mut mem, "SYS:work", SHARED_LOCK)
            .unwrap();
        let work_addr = addr_from_bptr(work_bptr);

        let old_bptr = dos
            .current_dir(work_addr)
            .expect("CurrentDir should succeed");
        assert_eq!(old_bptr, 0, "no previous current-dir lock yet");

        // Now relative resolution should find it.
        let inner_bptr = dos
            .lock(&mut heap, &mut mem, "inner.txt", SHARED_LOCK)
            .expect("relative lock should now resolve under SYS:work");
        assert_ne!(inner_bptr, 0);

        // Switching again returns the previous current-dir lock's BPTR.
        let root_bptr = dos.lock(&mut heap, &mut mem, "SYS:", SHARED_LOCK).unwrap();
        let root_addr = addr_from_bptr(root_bptr);
        let prev = dos.current_dir(root_addr).unwrap();
        assert_eq!(prev, work_bptr);

        // CurrentDir(0) restores the initial cwd.
        dos.current_dir(0).unwrap();
        assert!(
            dos.lock(&mut heap, &mut mem, "inner.txt", SHARED_LOCK)
                .is_err()
        );
    }

    /// amitools#280 / issue #320: restoring a directory whose lock was
    /// already released must still work, and `CurrentDir` must hand back
    /// the raw previous BPTR whether or not it is still a live lock.
    #[test]
    fn current_dir_restores_a_released_lock_and_returns_the_raw_old_bptr() {
        let tmp = TempDir::new("currentdir-released");
        fs::create_dir(tmp.path().join("work")).unwrap();
        fs::write(tmp.path().join("work/inner.txt"), b"x").unwrap();
        let mut heap = GuestHeap::new(0x1000, 0x8000);
        let mut mem = FlatMemory::new(0x8000);
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));

        let work_bptr = dos
            .lock(&mut heap, &mut mem, "SYS:work", SHARED_LOCK)
            .unwrap();
        let work_addr = addr_from_bptr(work_bptr);
        dos.current_dir(work_addr).unwrap();
        let root_bptr = dos.lock(&mut heap, &mut mem, "SYS:", SHARED_LOCK).unwrap();
        // old = CurrentDir(root); the old (work) lock is then released.
        let old = dos.current_dir(addr_from_bptr(root_bptr)).unwrap();
        assert_eq!(old, work_bptr);
        dos.unlock(&mut heap, work_addr);
        assert!(
            dos.lock(&mut heap, &mut mem, "inner.txt", SHARED_LOCK)
                .is_err(),
            "cwd is SYS: now"
        );

        // CurrentDir(old) with the already-released lock: succeeds, and
        // the directory is restored.
        let prev = dos
            .current_dir(work_addr)
            .expect("a released lock must not fail CurrentDir");
        assert_eq!(prev, root_bptr);
        dos.lock(&mut heap, &mut mem, "inner.txt", SHARED_LOCK)
            .expect("cwd should be SYS:work again");

        // Releasing the *current* lock doesn't change what the next
        // CurrentDir returns.
        dos.unlock(&mut heap, work_addr);
        assert_eq!(dos.current_dir(0).unwrap(), work_bptr);
    }

    /// A BPTR this runtime never issued is stored without error and
    /// leaves the cwd unchanged, rather than failing like an
    /// `ERROR_INVALID_LOCK` lookup (issue #320).
    #[test]
    fn current_dir_with_an_unknown_bptr_succeeds_and_keeps_the_cwd() {
        let tmp = TempDir::new("currentdir-unknown");
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        let before = dos.current_dir_name().unwrap();
        assert_eq!(dos.current_dir(0x7000).unwrap(), 0);
        assert_eq!(dos.current_dir_name().unwrap(), before);
        assert_eq!(
            dos.current_dir(0).unwrap(),
            crate::guestmem::bptr_from_addr(0x7000)
        );
    }

    #[test]
    fn current_dir_accepts_a_file_lock_and_relative_open_resolves_to_it() {
        // Real AmigaDOS's own documented idiom (CurrentDir(lock);
        // Open("", MODE_OLDFILE)) explicitly relies on CurrentDir
        // accepting a lock on a plain file, not just a directory --
        // confirmed against real Kickstart 3.1 for the exact real-world
        // trigger this test mirrors: MatchFirst locks a non-wildcard
        // target directly (the file itself), CurrentDir's into it, then
        // a real C: command (Type) opens the bare matched name relative
        // to that. See docs/plan.md's issue #10 writeup.
        let tmp = TempDir::new("currentdirfile");
        fs::create_dir(tmp.path().join("C")).unwrap();
        fs::write(tmp.path().join("C/Assign"), b"binary content").unwrap();
        let mut heap = GuestHeap::new(0x1000, 0x8000);
        let mut mem = FlatMemory::new(0x8000);
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));

        let file_bptr = dos
            .lock(&mut heap, &mut mem, "SYS:C/Assign", SHARED_LOCK)
            .expect("lock the file directly, matching MatchFirst's non-wildcard case");
        let file_addr = addr_from_bptr(file_bptr);

        dos.current_dir(file_addr)
            .expect("CurrentDir must accept a lock on a file, not just a directory");

        let relative_bptr = dos
            .lock(&mut heap, &mut mem, "Assign", SHARED_LOCK)
            .expect("relative lookup against a file cwd should resolve to that same file");
        assert_ne!(relative_bptr, 0);
    }

    #[test]
    fn name_from_lock_reports_the_canonical_path_for_parent_steps() {
        // A lock created via a path with AmigaDOS parent steps ('//')
        // and a lowercase volume spelling must report the canonical
        // path, the way real NameFromLock does (amitools PR #7's
        // real-FFS observation: dos.library gives "WB3.1:Devs/Networks"
        // no matter how the lock's path spelled it).
        let tmp = TempDir::new("namefromlock-canonical");
        fs::create_dir_all(tmp.path().join("work/sub")).unwrap();
        fs::create_dir(tmp.path().join("work/other")).unwrap();
        let mut heap = GuestHeap::new(0x1000, 0x8000);
        let mut mem = FlatMemory::new(0x8000);
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));

        let bptr = dos
            .lock(&mut heap, &mut mem, "sys:work/sub//other", SHARED_LOCK)
            .expect("parent step mid-path should resolve");
        let addr = addr_from_bptr(bptr);
        assert_eq!(dos.name_from_lock(addr).unwrap(), "SYS:work/other");
    }

    #[test]
    fn lock_above_the_volume_root_fails_like_a_missing_object() {
        let tmp = TempDir::new("lock-above-root");
        fs::create_dir(tmp.path().join("a")).unwrap();
        let mut heap = GuestHeap::new(0x1000, 0x8000);
        let mut mem = FlatMemory::new(0x8000);
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        let err = dos
            .lock(&mut heap, &mut mem, "SYS:/a", SHARED_LOCK)
            .unwrap_err();
        assert_eq!(err, ERROR_OBJECT_NOT_FOUND);
    }

    // --- End-to-end tests through Runtime, mirroring dosfile.rs's style ---

    fn load_words(mem: &mut FlatMemory, addr: u32, words: &[u16]) {
        let mut offset = addr;
        for &w in words {
            mem.write_u16(offset, w);
            offset += 2;
        }
    }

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

    fn runtime_with_program_and_extra(
        words: &[u16],
        extra_addr: u32,
        extra: &[u8],
        vfs_root: Option<&Path>,
    ) -> Runtime<M68kCpu> {
        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, words);
        for (i, &b) in extra.iter().enumerate() {
            mem.write_u8(extra_addr + i as u32, b);
        }
        let load_end = entry + 0x400;
        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                load_end,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        if let Some(root) = vfs_root {
            rt.set_vfs(vfs_over(root));
        }
        rt
    }

    #[test]
    fn end_to_end_lock_missing_returns_zero_and_ioerr() {
        let tmp = TempDir::new("e2e-lockmissing");
        let name = b"SYS:nope.txt\0";

        let mut words = Vec::new();
        let name_idx = words.len();
        words.push(move_imm_to_d(1));
        words.push(0);
        words.push(0);
        push_move_imm_to_d(&mut words, 2, SHARED_LOCK as u32);
        push_jsr(&mut words, 6, -84); // Lock(a6): D0 = BPTR or 0
        push_jsr(&mut words, 6, -132); // IoErr(a6)
        words.push(RTS);

        let name_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        patch_imm32(&mut words, name_idx, name_addr);

        let mut rt = runtime_with_program_and_extra(&words, name_addr, name, Some(tmp.path()));
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, ERROR_OBJECT_NOT_FOUND);
    }

    #[test]
    fn end_to_end_lock_existing_file_then_unlock() {
        let tmp = TempDir::new("e2e-lockfile");
        fs::write(tmp.path().join("f.txt"), b"hi").unwrap();
        let name = b"SYS:f.txt\0";

        let mut words = Vec::new();
        let name_idx = words.len();
        words.push(move_imm_to_d(1));
        words.push(0);
        words.push(0);
        push_move_imm_to_d(&mut words, 2, SHARED_LOCK as u32);
        push_jsr(&mut words, 6, -84); // Lock(a6): D0 = BPTR
        words.push(0x2001); // move.l d0,d1 (save BPTR for UnLock)
        push_jsr(&mut words, 6, -90); // UnLock(a6)
        words.push(0x7001); // moveq #1,d0 (exit code 1: reached the end)
        words.push(RTS);

        let name_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        patch_imm32(&mut words, name_idx, name_addr);

        let mut rt = runtime_with_program_and_extra(&words, name_addr, name, Some(tmp.path()));
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, 1);
    }

    /// A runtime whose `SYS:` is `root` and whose `DEVS:` is `SYS:Devs`, with
    /// the virtual file `DEVS:AudioModes/VOLAMOS` (issue #629) holding `mode`.
    fn runtime_with_a_virtual_file(
        words: &[u16],
        extra_addr: u32,
        extra: &[u8],
        root: &Path,
    ) -> (Runtime<M68kCpu>, crate::vfs::VirtualFilesDir) {
        fs::create_dir_all(root.join("Devs")).unwrap();
        let generated =
            crate::vfs::write_virtual_files(&[("DEVS:AudioModes/VOLAMOS", b"mode".as_slice())])
                .unwrap();
        let mut rt = runtime_with_program_and_extra(words, extra_addr, extra, None);
        rt.set_vfs(
            Vfs::new(VfsConfig {
                volumes: vec![("SYS".to_string(), root.to_path_buf())],
                assigns: vec![("DEVS".to_string(), vec!["SYS:Devs".to_string()])],
                cwd: "SYS:".to_string(),
                virtual_files: generated.files.clone(),
                ..Default::default()
            })
            .expect("build vfs"),
        );
        (rt, generated)
    }

    #[test]
    fn end_to_end_a_virtual_file_can_be_opened_and_read() {
        let tmp = TempDir::new("e2e-virtual-open");
        let name = b"DEVS:AudioModes/VOLAMOS\0";
        let mut words = Vec::new();
        let name_idx = words.len();
        words.push(move_imm_to_d(1)); // D1 = name (patched)
        words.push(0);
        words.push(0);
        push_move_imm_to_d(&mut words, 2, 1005); // D2 = MODE_OLDFILE
        push_jsr(&mut words, 6, -30); // Open(a6): D0 = fh
        words.push(0x2200); // move.l d0,d1
        push_move_imm_to_d(&mut words, 2, 0x10000); // D2 = buffer
        push_move_imm_to_d(&mut words, 3, 4); // D3 = length
        push_jsr(&mut words, 6, -42); // Read(a6): D0 = bytes read
        words.push(RTS);
        let name_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        patch_imm32(&mut words, name_idx, name_addr);

        let (mut rt, generated) = runtime_with_a_virtual_file(&words, name_addr, name, tmp.path());
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        let _ = fs::remove_dir_all(&generated.root);
        assert_eq!(code, 4, "Read should see the virtual file's four bytes");
        let read: Vec<u8> = (0..4).map(|i| rt.memory().read_u8(0x10000 + i)).collect();
        assert_eq!(read, b"mode");
    }

    #[test]
    fn end_to_end_the_directory_above_a_virtual_file_lists_it() {
        let tmp = TempDir::new("e2e-virtual-list");
        let name = b"DEVS:AudioModes\0";
        let mut words = Vec::new();
        let name_idx = words.len();
        words.push(move_imm_to_d(1)); // D1 = name (patched)
        words.push(0);
        words.push(0);
        push_move_imm_to_d(&mut words, 2, SHARED_LOCK as u32);
        push_jsr(&mut words, 6, -84); // Lock(a6): D0 = lock
        words.push(0x2600); // move.l d0,d3 (kept)
        words.push(0x2203); // move.l d3,d1
        push_move_imm_to_d(&mut words, 2, 0x10000); // D2 = fib
        push_jsr(&mut words, 6, -102); // Examine(a6)
        words.push(0x2203); // move.l d3,d1
        push_move_imm_to_d(&mut words, 2, 0x10000); // D2 = fib
        push_jsr(&mut words, 6, -108); // ExNext(a6): D0 = DOSTRUE
        words.push(RTS);
        let name_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        patch_imm32(&mut words, name_idx, name_addr);

        let (mut rt, generated) = runtime_with_a_virtual_file(&words, name_addr, name, tmp.path());
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        let _ = fs::remove_dir_all(&generated.root);
        assert_eq!(code, DOSTRUE as i32, "ExNext should find an entry");
        let entry = crate::guestmem::read_c_string(rt.memory(), 0x10000 + FIB_FILENAME_OFFSET);
        assert_eq!(entry, b"VOLAMOS");
    }

    #[test]
    fn end_to_end_a_virtual_file_cannot_be_deleted() {
        let tmp = TempDir::new("e2e-virtual-delete");
        let name = b"DEVS:AudioModes/VOLAMOS\0";
        let mut words = Vec::new();
        let name_idx = words.len();
        words.push(move_imm_to_d(1)); // D1 = name (patched)
        words.push(0);
        words.push(0);
        push_jsr(&mut words, 6, -72); // DeleteFile(a6): D0 = DOSTRUE/DOSFALSE
        words.push(RTS);
        let name_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        patch_imm32(&mut words, name_idx, name_addr);

        let (mut rt, generated) = runtime_with_a_virtual_file(&words, name_addr, name, tmp.path());
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        let still_there = generated.root.join("AudioModes/VOLAMOS").exists();
        let _ = fs::remove_dir_all(&generated.root);
        assert_eq!(code, 0, "DeleteFile on a read-only generated file fails");
        assert!(still_there);
    }

    #[test]
    fn end_to_end_lock_and_examine_against_a_lazy_default_volume_creates_it() {
        // Full-pipeline coverage for issue #43: a guest program's own
        // Lock/Examine calls against a lazy default volume (built by
        // `crate::config::built_in_defaults` in the real `volamos`
        // binary; reproduced here directly via VfsConfig) create the
        // directory through real trap dispatch, exactly like every
        // other Lock/Examine end-to-end test in this module.
        let tmp = TempDir::new("e2e-lazy-default");
        let sys_root = tmp.path().join("sys"); // does not exist yet
        let name = b"SYS:\0\0\0\0"; // padded so what follows stays aligned

        let mut words = Vec::new();
        let name_idx = words.len();
        words.push(move_imm_to_d(1)); // D1 = "SYS:" (patched)
        words.push(0);
        words.push(0);
        push_move_imm_to_d(&mut words, 2, SHARED_LOCK as u32);
        push_jsr(&mut words, 6, -84); // Lock(a6): D0 = BPTR
        words.push(0x2200); // move.l d0,d1 (lock for Examine)
        push_move_imm_to_d(&mut words, 2, 0x10000); // D2 = fib buffer
        push_jsr(&mut words, 6, -102); // Examine(a6): D0 = DOSTRUE/DOSFALSE
        words.push(RTS);

        let name_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        patch_imm32(&mut words, name_idx, name_addr);

        let mut rt = runtime_with_program_and_extra(&words, name_addr, name, None);
        rt.set_vfs(
            Vfs::new(VfsConfig {
                volumes: vec![("SYS".to_string(), sys_root.clone())],
                cwd: "SYS:".to_string(),
                lazy_volumes: vec![crate::vfs::LazyVolume {
                    root: sys_root.clone(),
                    companions: vec![],
                }],
                ..Default::default()
            })
            .expect("cwd validation must not require sys_root to exist yet"),
        );
        assert!(
            !sys_root.exists(),
            "constructing/installing the Vfs alone must not touch the host"
        );

        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, DOSTRUE as i32, "Lock+Examine should both succeed");
        assert!(
            sys_root.is_dir(),
            "SYS: should have been created by the guest's own Lock() call"
        );
    }

    #[test]
    fn end_to_end_open_after_current_dir_uses_new_cwd() {
        let tmp = TempDir::new("e2e-currentdir");
        fs::create_dir(tmp.path().join("work")).unwrap();
        fs::write(tmp.path().join("work/inner.txt"), b"present").unwrap();

        // Lock("SYS:work"), CurrentDir(that lock), then Open("inner.txt",
        // MODE_OLDFILE) should now find it via the relative path.
        let dir_name = b"SYS:work\0";
        let file_name = b"inner.txt\0";

        let mut words = Vec::new();
        let dir_name_idx = words.len();
        words.push(move_imm_to_d(1));
        words.push(0);
        words.push(0);
        push_move_imm_to_d(&mut words, 2, SHARED_LOCK as u32);
        push_jsr(&mut words, 6, -84); // Lock(a6): D0 = BPTR of SYS:work
        words.push(0x2200); // move.l d0,d1
        push_jsr(&mut words, 6, -126); // CurrentDir(a6): D0 = previous (0)

        let file_name_idx = words.len();
        words.push(move_imm_to_d(1));
        words.push(0);
        words.push(0);
        push_move_imm_to_d(&mut words, 2, MODE_NEWFILE as u32); // exists, but any mode works
        push_jsr(&mut words, 6, -30); // Open(a6): D0 = BPTR or 0
        words.push(RTS);

        let dir_name_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        let file_name_addr = dir_name_addr + dir_name.len() as u32;
        patch_imm32(&mut words, dir_name_idx, dir_name_addr);
        patch_imm32(&mut words, file_name_idx, file_name_addr);

        let mut extra = dir_name.to_vec();
        extra.extend_from_slice(file_name);
        let mut rt =
            runtime_with_program_and_extra(&words, dir_name_addr, &extra, Some(tmp.path()));
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_ne!(code, 0, "Open of the relative path should now succeed");
    }

    #[test]
    fn end_to_end_current_dir_writes_pr_current_dir() {
        let tmp = TempDir::new("e2e-prcurrentdir");
        fs::create_dir(tmp.path().join("work")).unwrap();
        let dir_name = b"SYS:work\0";

        // Lock("SYS:work"), keep the BPTR in D7, CurrentDir(it), then
        // exit with D7 so the test can compare it to pr_CurrentDir.
        let mut words = Vec::new();
        let dir_name_idx = words.len();
        words.push(move_imm_to_d(1));
        words.push(0);
        words.push(0);
        push_move_imm_to_d(&mut words, 2, SHARED_LOCK as u32);
        push_jsr(&mut words, 6, -84); // Lock(a6): D0 = BPTR of SYS:work
        words.push(0x2200); // move.l d0,d1
        words.push(0x2E00); // move.l d0,d7
        push_jsr(&mut words, 6, -126); // CurrentDir(a6)
        words.push(0x2007); // move.l d7,d0
        words.push(RTS);

        let dir_name_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        patch_imm32(&mut words, dir_name_idx, dir_name_addr);

        let mut rt =
            runtime_with_program_and_extra(&words, dir_name_addr, dir_name, Some(tmp.path()));
        let mut out = Vec::new();
        let lock_bptr = rt.run(&mut out, None).expect("run should succeed") as u32;
        assert_ne!(lock_bptr, 0, "Lock(SYS:work) should succeed");
        let task = rt.current_task();
        assert_eq!(
            rt.memory()
                .read_u32(task + crate::exectask::PR_CURRENT_DIR_OFFSET),
            lock_bptr,
            "CurrentDir must store its lock in the process's pr_CurrentDir"
        );
    }

    /// `set_vfs` with `cwd` as the initial current directory, running
    /// only an `rts`, so the test reads the process the guest starts with.
    fn runtime_with_cwd(root: &Path, cwd: &str) -> Runtime<M68kCpu> {
        let mut rt = runtime_with_program_and_extra(&[RTS], TRAP_TABLE_END + 2, &[], None);
        rt.set_vfs(
            Vfs::new(VfsConfig {
                volumes: vec![
                    ("SYS".to_string(), root.join("sys")),
                    ("Work".to_string(), root.join("work")),
                ],
                cwd: cwd.to_string(),
                ..Default::default()
            })
            .expect("build vfs"),
        );
        rt
    }

    #[test]
    fn initial_pr_current_dir_is_a_lock_on_the_starting_directory() {
        let tmp = TempDir::new("initial-prcurrentdir");
        fs::create_dir_all(tmp.path().join("work/sub")).unwrap();
        let rt = runtime_with_cwd(tmp.path(), "Work:sub");

        let bptr = rt
            .memory()
            .read_u32(rt.current_task() + crate::exectask::PR_CURRENT_DIR_OFFSET);
        assert_ne!(bptr, 0, "a Shell launch starts with pr_CurrentDir set");
        assert_eq!(
            rt.dos.name_from_lock(addr_from_bptr(bptr)).unwrap(),
            "Work:sub"
        );
    }

    #[test]
    fn initial_pr_current_dir_on_sys_stays_zero_and_leaves_the_host_alone() {
        let tmp = TempDir::new("initial-prcurrentdir-sys");
        let rt = runtime_with_cwd(tmp.path(), "SYS:");

        assert_eq!(
            rt.memory()
                .read_u32(rt.current_task() + crate::exectask::PR_CURRENT_DIR_OFFSET),
            0,
            "0 already means the boot volume's root"
        );
        assert!(!tmp.path().join("sys").exists());
    }

    #[test]
    fn end_to_end_name_from_lock_writes_the_absolute_path() {
        let tmp = TempDir::new("e2e-namefromlock");
        fs::create_dir(tmp.path().join("work")).unwrap();
        let dir_name = b"SYS:work\0";

        let mut words = Vec::new();
        let dir_name_idx = words.len();
        words.push(move_imm_to_d(1));
        words.push(0);
        words.push(0);
        push_move_imm_to_d(&mut words, 2, SHARED_LOCK as u32);
        push_jsr(&mut words, 6, -84); // Lock(a6): D0 = BPTR
        words.push(0x2200); // move.l d0,d1 (lock for NameFromLock)
        let buf_idx = push_move_imm_to_d(&mut words, 2, 0); // D2 = buffer (patched)
        push_move_imm_to_d(&mut words, 3, 64); // D3 = capacity
        push_jsr(&mut words, 6, -402); // NameFromLock(a6): D0 = DOSTRUE/DOSFALSE
        words.push(RTS);

        let dir_name_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        let buf_addr = dir_name_addr + dir_name.len() as u32;
        patch_imm32(&mut words, dir_name_idx, dir_name_addr);
        patch_imm32(&mut words, buf_idx, buf_addr);

        let mut rt =
            runtime_with_program_and_extra(&words, dir_name_addr, dir_name, Some(tmp.path()));
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, DOSTRUE as i32);
        assert_eq!(read_c_string(rt.memory(), buf_addr), b"SYS:work");
    }

    #[test]
    fn end_to_end_examine_fh_via_trap_dispatch() {
        let tmp = TempDir::new("e2e-examinefh");
        fs::write(tmp.path().join("f.txt"), b"hello").unwrap();
        let name = b"SYS:f.txt\0";

        let mut words = Vec::new();
        let name_idx = words.len();
        words.push(move_imm_to_d(1));
        words.push(0);
        words.push(0);
        push_move_imm_to_d(&mut words, 2, crate::dosfile::MODE_OLDFILE as u32);
        push_jsr(&mut words, 6, -30); // Open(a6): D0 = fh BPTR
        words.push(0x2200); // move.l d0,d1 (fh for ExamineFH)
        let fib_idx = push_move_imm_to_d(&mut words, 2, 0); // D2 = fib (patched)
        push_jsr(&mut words, 6, -390); // ExamineFH(a6): D0 = DOSTRUE/DOSFALSE
        words.push(RTS);

        let name_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        let fib_addr = name_addr + name.len() as u32;
        patch_imm32(&mut words, name_idx, name_addr);
        patch_imm32(&mut words, fib_idx, fib_addr);

        let mut rt = runtime_with_program_and_extra(&words, name_addr, name, Some(tmp.path()));
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, DOSTRUE as i32);
        assert_eq!(
            read_c_string(rt.memory(), fib_addr + FIB_FILENAME_OFFSET),
            b"f.txt"
        );
        assert_eq!(rt.memory().read_u32(fib_addr + FIB_SIZE_OFFSET), 5);
    }

    #[test]
    fn end_to_end_dup_lock_from_fh_via_trap_dispatch() {
        let tmp = TempDir::new("e2e-duplockfromfh");
        fs::write(tmp.path().join("f.txt"), b"hi").unwrap();
        let name = b"SYS:f.txt\0";

        let mut words = Vec::new();
        let name_idx = words.len();
        words.push(move_imm_to_d(1));
        words.push(0);
        words.push(0);
        push_move_imm_to_d(&mut words, 2, crate::dosfile::MODE_OLDFILE as u32);
        push_jsr(&mut words, 6, -30); // Open(a6): D0 = fh BPTR
        words.push(0x2200); // move.l d0,d1 (fh for DupLockFromFH)
        push_jsr(&mut words, 6, -372); // DupLockFromFH(a6): D0 = lock BPTR
        words.push(0x2200); // move.l d0,d1 (lock for NameFromLock)
        let buf_idx = push_move_imm_to_d(&mut words, 2, 0); // D2 = buffer (patched)
        push_move_imm_to_d(&mut words, 3, 64); // D3 = capacity
        push_jsr(&mut words, 6, -402); // NameFromLock(a6): D0 = DOSTRUE/DOSFALSE
        words.push(RTS);

        let name_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        let buf_addr = name_addr + name.len() as u32;
        patch_imm32(&mut words, name_idx, name_addr);
        patch_imm32(&mut words, buf_idx, buf_addr);

        let mut rt = runtime_with_program_and_extra(&words, name_addr, name, Some(tmp.path()));
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, DOSTRUE as i32);
        assert_eq!(read_c_string(rt.memory(), buf_addr), b"SYS:f.txt");
    }

    #[test]
    fn end_to_end_parent_of_fh_via_trap_dispatch() {
        let tmp = TempDir::new("e2e-parentoffh");
        fs::create_dir(tmp.path().join("a")).unwrap();
        fs::write(tmp.path().join("a/f.txt"), b"hi").unwrap();
        let name = b"SYS:a/f.txt\0";

        let mut words = Vec::new();
        let name_idx = words.len();
        words.push(move_imm_to_d(1));
        words.push(0);
        words.push(0);
        push_move_imm_to_d(&mut words, 2, crate::dosfile::MODE_OLDFILE as u32);
        push_jsr(&mut words, 6, -30); // Open(a6): D0 = fh BPTR
        words.push(0x2200); // move.l d0,d1 (fh for ParentOfFH)
        push_jsr(&mut words, 6, -384); // ParentOfFH(a6): D0 = lock BPTR
        words.push(0x2200); // move.l d0,d1 (lock for NameFromLock)
        let buf_idx = push_move_imm_to_d(&mut words, 2, 0); // D2 = buffer (patched)
        push_move_imm_to_d(&mut words, 3, 64); // D3 = capacity
        push_jsr(&mut words, 6, -402); // NameFromLock(a6): D0 = DOSTRUE/DOSFALSE
        words.push(RTS);

        let name_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        let buf_addr = name_addr + name.len() as u32;
        patch_imm32(&mut words, name_idx, name_addr);
        patch_imm32(&mut words, buf_idx, buf_addr);

        let mut rt = runtime_with_program_and_extra(&words, name_addr, name, Some(tmp.path()));
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, DOSTRUE as i32);
        assert_eq!(read_c_string(rt.memory(), buf_addr), b"SYS:a");
    }

    #[test]
    fn end_to_end_get_current_dir_name_via_trap_dispatch() {
        let tmp = TempDir::new("e2e-getcurrentdirname");

        let mut words = Vec::new();
        let buf_idx = push_move_imm_to_d(&mut words, 1, 0); // D1 = buffer (patched)
        push_move_imm_to_d(&mut words, 2, 64); // D2 = capacity
        push_jsr(&mut words, 6, -564); // GetCurrentDirName(a6): D0 = DOSTRUE/DOSFALSE
        words.push(RTS);

        let buf_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        patch_imm32(&mut words, buf_idx, buf_addr);

        let mut rt = runtime_with_program_and_extra(&words, 0, &[], Some(tmp.path()));
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, DOSTRUE as i32);
        assert_eq!(read_c_string(rt.memory(), buf_addr), b"SYS:");
    }

    #[test]
    fn end_to_end_create_dir_then_same_lock_via_trap_dispatch() {
        let tmp = TempDir::new("e2e-createdir-samelock");
        let name = b"SYS:newdir\0";

        // CreateDir(name) -> D0 = lock #1, saved in D3. Lock(name,
        // SHARED_LOCK) -> D0 = lock #2 on the same (now-existing)
        // directory, moved to D1. D3 -> D2. SameLock(D1, D2) -> D0.
        let mut words = Vec::new();
        let name_idx = words.len();
        words.push(move_imm_to_d(1)); // D1 = name (patched)
        words.push(0);
        words.push(0);
        push_jsr(&mut words, 6, -120); // CreateDir(a6): D0 = lock #1
        words.push(0x2600); // move.l d0,d3 (save lock #1)

        let name_idx2 = words.len();
        words.push(move_imm_to_d(1)); // D1 = name again (patched)
        words.push(0);
        words.push(0);
        push_move_imm_to_d(&mut words, 2, SHARED_LOCK as u32); // D2 = access mode
        push_jsr(&mut words, 6, -84); // Lock(a6): D0 = lock #2
        words.push(0x2200); // move.l d0,d1 (D1 = lock #2)
        words.push(0x2403); // move.l d3,d2 (D2 = lock #1)
        push_jsr(&mut words, 6, -420); // SameLock(a6): D0 = LOCK_SAME
        words.push(RTS);

        let name_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        patch_imm32(&mut words, name_idx, name_addr);
        patch_imm32(&mut words, name_idx2, name_addr);

        let mut rt = runtime_with_program_and_extra(&words, name_addr, name, Some(tmp.path()));
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, LOCK_SAME);
        assert!(tmp.path().join("newdir").is_dir());
    }

    #[test]
    fn end_to_end_delete_file_removes_the_host_file() {
        let tmp = TempDir::new("e2e-deletefile");
        fs::write(tmp.path().join("f.txt"), b"hi").unwrap();
        let name = b"SYS:f.txt\0";

        let mut words = Vec::new();
        let name_idx = words.len();
        words.push(move_imm_to_d(1)); // D1 = name (patched)
        words.push(0);
        words.push(0);
        push_jsr(&mut words, 6, -72); // DeleteFile(a6): D0 = DOSTRUE/DOSFALSE
        words.push(RTS);

        let name_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        patch_imm32(&mut words, name_idx, name_addr);

        let mut rt = runtime_with_program_and_extra(&words, name_addr, name, Some(tmp.path()));
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, DOSTRUE as i32);
        assert!(!tmp.path().join("f.txt").exists());
    }

    #[test]
    fn end_to_end_rename_renames_the_host_file() {
        let tmp = TempDir::new("e2e-rename");
        fs::write(tmp.path().join("old.txt"), b"hi").unwrap();
        let old_name = b"SYS:old.txt\0";
        let new_name = b"SYS:new.txt\0";

        let mut words = Vec::new();
        let old_idx = words.len();
        words.push(move_imm_to_d(1)); // D1 = old name (patched)
        words.push(0);
        words.push(0);
        let new_idx = words.len();
        words.push(move_imm_to_d(2)); // D2 = new name (patched)
        words.push(0);
        words.push(0);
        push_jsr(&mut words, 6, -78); // Rename(a6): D0 = DOSTRUE/DOSFALSE
        words.push(RTS);

        let old_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        let new_addr = old_addr + old_name.len() as u32;
        patch_imm32(&mut words, old_idx, old_addr);
        patch_imm32(&mut words, new_idx, new_addr);

        let mut extra = old_name.to_vec();
        extra.extend_from_slice(new_name);
        let mut rt = runtime_with_program_and_extra(&words, old_addr, &extra, Some(tmp.path()));
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, DOSTRUE as i32);
        assert!(!tmp.path().join("old.txt").exists());
        assert_eq!(fs::read(tmp.path().join("new.txt")).unwrap(), b"hi");
    }

    #[test]
    fn end_to_end_change_mode_on_a_lock_via_trap_dispatch() {
        let tmp = TempDir::new("e2e-changemode-lock");
        fs::write(tmp.path().join("f.txt"), b"hi").unwrap();
        let name = b"SYS:f.txt\0";

        let mut words = Vec::new();
        let name_idx = words.len();
        words.push(move_imm_to_d(1)); // D1 = name (patched)
        words.push(0);
        words.push(0);
        push_move_imm_to_d(&mut words, 2, SHARED_LOCK as u32); // D2 = SHARED_LOCK
        push_jsr(&mut words, 6, -84); // Lock(a6): D0 = lock BPTR
        words.push(0x2200); // move.l d0,d1 (type CHANGE_LOCK below overwrites d1, so save first)
        words.push(0x2401); // move.l d1,d2 (lock -> D2, ChangeMode's object register)
        push_move_imm_to_d(&mut words, 1, CHANGE_LOCK as u32); // D1 = CHANGE_LOCK
        push_move_imm_to_d(&mut words, 3, EXCLUSIVE_LOCK as u32); // D3 = newmode
        push_jsr(&mut words, 6, -450); // ChangeMode(a6): D0 = DOSTRUE/DOSFALSE
        words.push(RTS);

        let name_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        patch_imm32(&mut words, name_idx, name_addr);

        let mut rt = runtime_with_program_and_extra(&words, name_addr, name, Some(tmp.path()));
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, DOSTRUE as i32);
    }

    #[test]
    fn end_to_end_change_mode_on_an_unknown_lock_returns_dosfalse() {
        let mut words = vec![
            move_imm_to_d(1), // D1 = CHANGE_LOCK
            0,
            CHANGE_LOCK as u16,
            move_imm_to_d(2), // D2 = a bogus lock BPTR, never allocated
            0,
            0x7FFF,
            move_imm_to_d(3), // D3 = newmode (irrelevant)
            0,
            EXCLUSIVE_LOCK as u16,
        ];
        words.extend_from_slice(&[jsr_disp16(6), (-450i16) as u16]); // ChangeMode(a6)
        words.push(RTS);

        let mut rt = runtime_with_program_and_extra(&words, TRAP_TABLE_END, &[], None);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, DOSFALSE as i32);
    }

    #[test]
    fn end_to_end_make_link_hard_via_trap_dispatch() {
        let tmp = TempDir::new("e2e-makelink-hard");
        fs::write(tmp.path().join("orig.txt"), b"hello").unwrap();
        let orig_name = b"SYS:orig.txt\0";
        let link_name = b"SYS:link.txt\0";

        let mut words = Vec::new();
        let orig_idx = push_move_imm_to_d(&mut words, 1, 0); // D1 = orig name (patched)
        push_move_imm_to_d(&mut words, 2, SHARED_LOCK as u32); // D2 = SHARED_LOCK
        push_jsr(&mut words, 6, -84); // Lock(a6): D0 = lock BPTR
        words.push(0x2400); // move.l d0,d2 (lock -> D2, MakeLink's dest)
        let link_idx = push_move_imm_to_d(&mut words, 1, 0); // D1 = link name (patched)
        push_move_imm_to_d(&mut words, 3, 0); // D3 = soft (FALSE: hard link)
        push_jsr(&mut words, 6, -444); // MakeLink(a6): D0 = DOSTRUE/DOSFALSE
        words.push(RTS);

        let orig_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        let link_addr = orig_addr + orig_name.len() as u32;
        patch_imm32(&mut words, orig_idx, orig_addr);
        patch_imm32(&mut words, link_idx, link_addr);

        let mut extra = Vec::new();
        extra.extend_from_slice(orig_name);
        extra.extend_from_slice(link_name);
        let mut rt = runtime_with_program_and_extra(&words, orig_addr, &extra, Some(tmp.path()));
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, DOSTRUE as i32);
        assert_eq!(fs::read(tmp.path().join("link.txt")).unwrap(), b"hello");
    }

    #[test]
    fn end_to_end_make_link_hard_on_an_unknown_lock_returns_dosfalse_and_ioerr() {
        let link_name = b"SYS:link.txt\0";
        let tmp = TempDir::new("e2e-makelink-hard-badlock");

        let mut words = Vec::new();
        let link_idx = push_move_imm_to_d(&mut words, 1, 0); // D1 = link name (patched)
        push_move_imm_to_d(&mut words, 2, 0x7FFF); // D2 = a bogus lock BPTR, never allocated
        push_move_imm_to_d(&mut words, 3, 0); // D3 = soft (FALSE)
        push_jsr(&mut words, 6, -444); // MakeLink(a6): D0 = DOSTRUE/DOSFALSE
        push_jsr(&mut words, 6, -132); // IoErr(a6)
        words.push(RTS);

        let link_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        patch_imm32(&mut words, link_idx, link_addr);

        let mut rt = runtime_with_program_and_extra(&words, link_addr, link_name, Some(tmp.path()));
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, ERROR_INVALID_LOCK);
    }

    #[test]
    #[cfg(unix)]
    fn end_to_end_read_link_via_trap_dispatch() {
        let tmp = TempDir::new("e2e-readlink");
        fs::write(tmp.path().join("orig.txt"), b"hello").unwrap();
        // The symlink itself is created directly through the host fs
        // (not via a volamos call) -- this test only needs to exercise
        // ReadLink's own real LVO offset/register assignments, not
        // MakeLink's (covered separately above).
        std::os::unix::fs::symlink(tmp.path().join("orig.txt"), tmp.path().join("link.txt"))
            .unwrap();
        let dir_name = b"SYS:\0";
        let path_name = b"link.txt\0";

        let mut words = Vec::new();
        let dir_idx = push_move_imm_to_d(&mut words, 1, 0); // D1 = dir name (patched)
        push_move_imm_to_d(&mut words, 2, SHARED_LOCK as u32); // D2 = SHARED_LOCK
        push_jsr(&mut words, 6, -84); // Lock(a6): D0 = lock BPTR
        words.push(0x2400); // move.l d0,d2 (lock -> D2, ReadLink's lock arg)
        push_move_imm_to_d(&mut words, 1, 0); // D1 = port (ignored)
        let path_idx = push_move_imm_to_d(&mut words, 3, 0); // D3 = path (patched)
        let buf_idx = push_move_imm_to_d(&mut words, 4, 0); // D4 = buffer (patched)
        push_move_imm_to_d(&mut words, 5, 256); // D5 = buffer size
        push_jsr(&mut words, 6, -438); // ReadLink(a6): D0 = DOSTRUE/DOSFALSE
        words.push(RTS);

        let dir_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        let path_addr = dir_addr + dir_name.len() as u32;
        let buf_addr = path_addr + path_name.len() as u32;
        patch_imm32(&mut words, dir_idx, dir_addr);
        patch_imm32(&mut words, path_idx, path_addr);
        patch_imm32(&mut words, buf_idx, buf_addr);

        let mut extra = Vec::new();
        extra.extend_from_slice(dir_name);
        extra.extend_from_slice(path_name);
        let mut rt = runtime_with_program_and_extra(&words, dir_addr, &extra, Some(tmp.path()));
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, DOSTRUE as i32);
        let target = crate::guestmem::read_c_string(rt.memory(), buf_addr);
        assert_eq!(target, b"SYS:orig.txt", "the Amiga name, not the host path");
    }

    #[test]
    fn end_to_end_read_link_on_a_plain_file_returns_dosfalse_and_ioerr() {
        let tmp = TempDir::new("e2e-readlink-notlink");
        fs::write(tmp.path().join("f.txt"), b"hi").unwrap();
        let dir_name = b"SYS:\0\0\0";
        let path_name = b"f.txt\0";

        let mut words = Vec::new();
        let dir_idx = push_move_imm_to_d(&mut words, 1, 0); // D1 = dir name (patched)
        push_move_imm_to_d(&mut words, 2, SHARED_LOCK as u32); // D2 = SHARED_LOCK
        push_jsr(&mut words, 6, -84); // Lock(a6): D0 = lock BPTR
        words.push(0x2400); // move.l d0,d2 (lock -> D2, ReadLink's lock arg)
        push_move_imm_to_d(&mut words, 1, 0); // D1 = port (ignored)
        let path_idx = push_move_imm_to_d(&mut words, 3, 0); // D3 = path (patched)
        push_move_imm_to_d(&mut words, 4, 0x10000); // D4 = buffer
        push_move_imm_to_d(&mut words, 5, 256); // D5 = buffer size
        push_jsr(&mut words, 6, -438); // ReadLink(a6): D0 = DOSTRUE/DOSFALSE
        push_jsr(&mut words, 6, -132); // IoErr(a6)
        words.push(RTS);

        let dir_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        let path_addr = dir_addr + dir_name.len() as u32;
        patch_imm32(&mut words, dir_idx, dir_addr);
        patch_imm32(&mut words, path_idx, path_addr);

        let mut extra = Vec::new();
        extra.extend_from_slice(dir_name);
        extra.extend_from_slice(path_name);
        let mut rt = runtime_with_program_and_extra(&words, dir_addr, &extra, Some(tmp.path()));
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, ERROR_OBJECT_WRONG_TYPE);
    }

    #[test]
    fn rename_to_a_different_case_of_the_same_name_works_362() {
        let tmp = TempDir::new("rename-case");
        fs::write(tmp.path().join("foo"), b"x").unwrap();
        let mut dos = DosState::new(Some(vfs_over(tmp.path())));
        dos.rename("SYS:foo", "SYS:Foo")
            .expect("a case change is a rename");
        let names: Vec<String> = fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["Foo".to_string()]);

        // A trailing slash still names the last component; onto its own
        // exact name the target exists, as it always did.
        dos.rename("SYS:Foo", "SYS:foo/").expect("trailing slash");
        assert_eq!(
            dos.rename("SYS:foo", "SYS:foo"),
            Err(crate::dosfile::ERROR_OBJECT_EXISTS)
        );
        dos.rename("SYS:foo", "SYS:Foo").unwrap();

        // Renaming onto a *different* existing file still fails.
        fs::write(tmp.path().join("Bar"), b"y").unwrap();
        assert_eq!(
            dos.rename("SYS:Foo", "SYS:bar"),
            Err(crate::dosfile::ERROR_OBJECT_EXISTS)
        );
    }

    #[test]
    fn parent_dir_of_an_assign_root_is_the_directory_above_its_target_362() {
        let tmp = TempDir::new("parentdir-assign");
        fs::create_dir(tmp.path().join("C")).unwrap();
        let vfs = Vfs::new(VfsConfig {
            volumes: vec![("SYS".to_string(), tmp.path().to_path_buf())],
            assigns: vec![("C".to_string(), vec!["SYS:C".to_string()])],
            cwd: "SYS:".to_string(),
            ..Default::default()
        })
        .unwrap();
        let mut heap = GuestHeap::new(0x1000, 0x4000);
        let mut mem = FlatMemory::new(0x4000);
        let mut dos = DosState::new(Some(vfs));

        let c = addr_from_bptr(dos.lock(&mut heap, &mut mem, "C:", SHARED_LOCK).unwrap());
        let parent = dos.parent_dir(&mut heap, &mut mem, c).unwrap();
        assert_ne!(parent, 0, "C: sits inside SYS:");
        assert_eq!(dos.name_from_lock(addr_from_bptr(parent)).unwrap(), "SYS:");

        let sys = addr_from_bptr(dos.lock(&mut heap, &mut mem, "SYS:", SHARED_LOCK).unwrap());
        assert_eq!(
            dos.parent_dir(&mut heap, &mut mem, sys),
            Ok(0),
            "a volume root has none"
        );
    }
}
