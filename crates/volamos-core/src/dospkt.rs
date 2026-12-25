//! `dos.library` `DoPkt`: synchronous direct packet communication.
//!
//! Found missing while running the real Workbench 3.1.4 `C:/Info`
//! binary: real `Info` bypasses the `Info()` library wrapper and sends
//! `ACTION_DISK_INFO`/`ACTION_INFO` packets straight to a volume's
//! `dol_Task`, per real AmigaDOS convention (the RKRM's own
//! `NameOfVolume` example code does the same thing for
//! `ACTION_CURRENT_VOLUME`).
//!
//! # Scope: three packet types, real host capacity
//!
//! This runtime has no real handler processes (see `crate::dosdevproc`'s
//! module docs for the established "no packet round-trip" scope
//! boundary this continues), so `DoPkt` doesn't actually send anything
//! anywhere -- it recognizes `port` as one of `crate::dosdevlist`'s
//! per-volume synthetic task ids ([`crate::dosdevlist::volume_for_task_id`])
//! and answers three packet types directly for a known volume:
//! `ACTION_IS_FILESYSTEM` (always `DOSTRUE` -- every volume this runtime
//! knows about is backed by a real host directory), and
//! `ACTION_DISK_INFO`/`ACTION_INFO`, which fill a `struct InfoData`.
//!
//! The capacity fields (`id_NumBlocks`/`id_NumBlocksUsed`/
//! `id_BytesPerBlock`) report the host filesystem behind the volume
//! (`statvfs`, issue #319, as amitools#275 does for vamos): total size
//! and the space *available to the user* (`f_bavail`, so the free count
//! matches what a write can really use), in 512-byte blocks, the block
//! size doubled until the count fits the signed 32-bit LONG real
//! `Info` formats it from ([`scale_capacity`]). Two volumes on the same
//! host filesystem therefore report overlapping capacity, and the
//! numbers change as the host fills up. The earlier fixed answer (a
//! constant 100,000 blocks, nothing used) is kept only as the fallback
//! when the host can't be asked (non-Unix hosts, or a `statvfs`
//! failure). Any other packet type, or a `port` this runtime doesn't
//! recognize, fails cleanly with `ERROR_ACTION_NOT_KNOWN` (the real,
//! documented "handler doesn't understand this packet" convention)
//! rather than panicking or lying.
//!
//! # Known gap: `Info`'s "Mounted disks" table
//!
//! Real `Info`'s output has two sections: "Mounted disks" (keyed by
//! *device* unit, e.g. `DF0`) and "Volumes available" (keyed by
//! *volume* name). This runtime only models volumes, not the
//! underlying device units they'd be mounted on (see
//! `crate::dosdevlist`'s "Scope: volumes only" docs), so the real
//! `Info` binary's "Mounted disks" row for a volume this runtime backs
//! prints `Invalid/unknown` in its size/status columns -- it can't find
//! a device entry to report on -- while the "Volumes available" section
//! (which only needs what `DoPkt` answers here) prints correctly.
//! Confirmed harmless: `Info` still exits `0` and prints the volume as
//! `[Mounted]`. Modeling fake per-volume device units to fix the first
//! table's cosmetics wasn't judged worth the added complexity for a
//! purely cosmetic gap.
//!
//! # `struct InfoData` layout
//!
//! ```text
//! offset  0  id_NumSoftErrors  LONG
//! offset  4  id_UnitNumber     LONG
//! offset  8  id_DiskState      LONG  (ID_VALIDATED)
//! offset 12  id_NumBlocks      LONG
//! offset 16  id_NumBlocksUsed  LONG
//! offset 20  id_BytesPerBlock  LONG
//! offset 24  id_DiskType       LONG  (ID_DOS_DISK)
//! offset 28  id_VolumeNode     BPTR  (a console's: its Window, 0 here)
//! offset 32  id_InUse          LONG
//! -- total 36 bytes
//! ```

use crate::cpu::{Cpu, DataRegister};
use crate::dispatch::{DOS_LIBRARY_BASE, DispatchError, HandlerContext, LibraryTable};
use crate::dosfile::{
    ERROR_ACTION_NOT_KNOWN, ERROR_OBJECT_NOT_FOUND, MODE_NEWFILE, MODE_OLDFILE, MODE_READWRITE,
};
use crate::guestmem::{addr_from_bptr, bptr_from_addr, read_bstr, read_c_string};
use crate::lvos::dos::DOS_LVOS;
use crate::memory::AddressSpace;

const ACTION_DISK_INFO: u32 = 25;
const ACTION_INFO: u32 = 26;
const ACTION_IS_FILESYSTEM: u32 = 1027;

// The file-I/O packet types [`handle_fs_packet`] answers -- the four
// that implement `Read`/`Write`/`Seek`/`Close` at the packet level, per
// the RKRM's `packet-documentation.md` (each cited at its match arm).
const ACTION_READ: u32 = 82;
const ACTION_WRITE: u32 = 87;
const ACTION_END: u32 = 1007;
const ACTION_SEEK: u32 = 1008;

// Issue #186 (ixemul's AllocDosObject(DOS_FILEHANDLE) + raw packet
// I/O): the open/lock/examine/link packet types `handle_fs_packet` now
// also answers. `ACTION_FINDINPUT`/`ACTION_FINDOUTPUT`/
// `ACTION_FINDUPDATE`'s numeric values are literally `MODE_OLDFILE`/
// `MODE_NEWFILE`/`MODE_READWRITE` (RKRM `packet-documentation.md`:
// "`Open()`... copies the packet type from its second argument"), so
// they're aliased from `crate::dosfile` rather than re-declared, to
// keep the two definitions from ever drifting apart.
const ACTION_FINDINPUT: u32 = MODE_OLDFILE as u32;
const ACTION_FINDOUTPUT: u32 = MODE_NEWFILE as u32;
const ACTION_FINDUPDATE: u32 = MODE_READWRITE as u32;
const ACTION_LOCATE_OBJECT: u32 = 8;
const ACTION_EXAMINE_FH: u32 = 1034;
const ACTION_READ_LINK: u32 = 1024;

// Issue #196: the rest of what ixemul.library sends for paths (mkdir,
// unlink/rmdir, rename, chmod, utime, chown, link/symlink, statfs, and
// select() on a console), each over the same DosState code the
// matching dos.library call uses.
const ACTION_CREATE_DIR: u32 = 22;
const ACTION_DELETE_OBJECT: u32 = 16;
const ACTION_RENAME_OBJECT: u32 = 17;
const ACTION_SET_PROTECT: u32 = 21;
const ACTION_SET_DATE: u32 = 34;
const ACTION_SET_OWNER: u32 = 1036;
const ACTION_MAKE_LINK: u32 = 1021;
const ACTION_SET_FILE_SIZE: u32 = 1022;
const ACTION_WAIT_CHAR: u32 = 20;
/// `ACTION_SCREEN_MODE` (994): `dp_Arg1` = the mode (0 `CON:`, 1 `RAW:`,
/// 2 medium), what `SetMode` sends.
const ACTION_SCREEN_MODE: u32 = 994;

/// `ACTION_MAKE_LINK`'s `dp_Arg4` for a soft link (`LINK_SOFT`, dos/dos.h).
const LINK_SOFT: u32 = 1;

// --- struct DosPacket field offsets (dos/dosextens.h) -- all LONGs. ---

/// `dp_Port`: the `MsgPort` the handler sends the packet back to once
/// done -- per the RKRM's `direct-packet-communication.md`, "the reply
/// port of the message in `mn_ReplyPort` is *not* used; instead, the
/// message carrying the packet is sent back to `dp_Port`".
const DP_PORT: u32 = 4;
const DP_TYPE: u32 = 8;
const DP_RES1: u32 = 12;
const DP_RES2: u32 = 16;
const DP_ARG1: u32 = 20;
const DP_ARG2: u32 = 24;
const DP_ARG3: u32 = 28;
/// `dp_Arg4` -- only `ACTION_READ_LINK` (issue #186) uses this one.
const DP_ARG4: u32 = 32;
/// Whether `action` reads `dp_Arg4`.
///
/// Consulted so [`handle_fs_packet`] reads that longword only for the
/// actions that actually use it. Reading it unconditionally looks
/// harmless and isn't: a guest builds its packet by filling the fields
/// its action needs, so for `ACTION_READ` the `dp_Arg4` longword is
/// whatever the allocation happened to contain -- and
/// `--sanitize-uninit` then reports a read of uninitialized memory
/// that the guest never performed. The real SAS/C `sc1.library`
/// packet loop (issue #24) does exactly this on every read, and a
/// packet allocated to end at `dp_Arg4` would also take a spurious
/// redzone hit. Found in review of issue #288.
fn action_reads_arg4(action: u32) -> bool {
    matches!(
        action,
        ACTION_READ_LINK
            | ACTION_RENAME_OBJECT
            | ACTION_SET_PROTECT
            | ACTION_SET_DATE
            | ACTION_SET_OWNER
            | ACTION_MAKE_LINK
    )
}

const ID_VALIDATED: u32 = 82;
/// `id_DiskState` for a write-protected disk (NDK 3.2 `dos/dos.h`): what a
/// read-only volume reports (issue #455).
const ID_WRITE_PROTECTED: u32 = 80;
const ID_DOS_DISK: u32 = 0x444F_5300;
/// `id_DiskType` from a console handler in cooked mode, `'CON\0'`, and in
/// raw mode, `'RAW\0'` (RKRM `packet-documentation.md`).
const ID_CON_CONSOLE: u32 = 0x434F_4E00;
const ID_RAW_CONSOLE: u32 = 0x5241_5700;
/// `sizeof(struct InfoData)`.
const INFODATA_SIZE: u32 = 36;

const ID_NUMSOFTERRORS_OFFSET: u32 = 0;
const ID_UNITNUMBER_OFFSET: u32 = 4;
const ID_DISKSTATE_OFFSET: u32 = 8;
const ID_NUMBLOCKS_OFFSET: u32 = 12;
const ID_NUMBLOCKSUSED_OFFSET: u32 = 16;
const ID_BYTESPERBLOCK_OFFSET: u32 = 20;
const ID_DISKTYPE_OFFSET: u32 = 24;
const ID_VOLUMENODE_OFFSET: u32 = 28;
const ID_INUSE_OFFSET: u32 = 32;

/// Fallback capacity when the host filesystem can't be queried -- see
/// the module docs.
const FIXED_NUM_BLOCKS: u32 = 100_000;
const BYTES_PER_BLOCK: u32 = 512;

const DOSTRUE: u32 = 0xFFFF_FFFF;
const DOSFALSE: u32 = 0;
/// The `-1` a packet's `dp_Res1` reports for a failed
/// `ACTION_READ`/`ACTION_WRITE`/`ACTION_SEEK` -- numerically the same
/// word as [`DOSTRUE`], named separately because the packet contract's
/// "-1 = error" and the boolean contract's "-1 = success" mean opposite
/// things.
const RESULT_ERROR: u32 = 0xFFFF_FFFF;

/// The Amiga path a path packet names: the BSTR at `name_bptr`,
/// relative to the lock at `lock_bptr` (`0` for the current volume's
/// root), as for `ACTION_LOCATE_OBJECT`.
fn path_arg(
    dos: &crate::dosfile::DosState,
    mem: &dyn AddressSpace,
    lock_bptr: u32,
    name_bptr: u32,
) -> Result<String, i32> {
    let name = crate::guestmem::guest_name(&read_bstr(mem, addr_from_bptr(name_bptr)));
    dos.combine_lock_path(addr_from_bptr(lock_bptr), &name)
}

/// `Res1`/`Res2` for a boolean action.
fn bool_result(result: Result<(), i32>) -> (u32, u32) {
    match result {
        Ok(()) => (DOSTRUE, 0),
        Err(code) => (DOSFALSE, code as u32),
    }
}

/// Whether `path` names an existing object, as `ERROR_OBJECT_NOT_FOUND`
/// (or the VFS's own error) when it does not.
/// `Err(ERROR_DISK_WRITE_PROTECTED)` when `path` is on a read-only volume
/// (issue #455); a path that doesn't resolve is left to
/// [`object_exists`].
fn object_writable(dos: &crate::dosfile::DosState, path: &str) -> Result<(), i32> {
    let vfs = dos.vfs.as_ref().ok_or(ERROR_OBJECT_NOT_FOUND)?;
    match vfs.resolve(path, crate::vfs::ResolveMode::MustExist) {
        Ok(host_path) => vfs
            .check_writable(&host_path)
            .map_err(|e| crate::dosfile::map_vfs_error(&e)),
        Err(_) => Ok(()),
    }
}

fn object_exists(dos: &crate::dosfile::DosState, path: &str) -> Result<(), i32> {
    let vfs = dos.vfs.as_ref().ok_or(ERROR_OBJECT_NOT_FOUND)?;
    vfs.resolve(path, crate::vfs::ResolveMode::MustExist)
        .map(|_| ())
        .map_err(|e| crate::dosfile::map_vfs_error(&e))
}

/// `(id_NumBlocks, id_NumBlocksUsed, id_BytesPerBlock)` for a
/// filesystem of `total_bytes` with `avail_bytes` usable: 512-byte
/// blocks, doubled while the block count would overflow a signed
/// 32-bit LONG (real `Info` reads these as signed).
fn scale_capacity(total_bytes: u64, avail_bytes: u64) -> (u32, u32, u32) {
    let mut block = u64::from(BYTES_PER_BLOCK);
    while total_bytes / block > i32::MAX as u64 {
        block *= 2;
    }
    let total = total_bytes / block;
    let free = avail_bytes.min(total_bytes) / block;
    (total as u32, (total - free) as u32, block as u32)
}

/// The host filesystem's `(total, available-to-user)` bytes behind
/// `path`, or `None` if it can't be asked.
// The `statvfs` field widths differ per platform (u32 on macOS's block
// counts, u64 elsewhere), so the casts are needed on some hosts and
// redundant on others.
#[cfg(unix)]
#[allow(clippy::unnecessary_cast)]
fn host_space(path: &std::path::Path) -> Option<(u64, u64)> {
    use std::os::unix::ffi::OsStrExt;
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut st = std::mem::MaybeUninit::<libc::statvfs>::zeroed();
    // SAFETY: `c_path` is NUL-terminated and `st` is a valid out-pointer.
    if unsafe { libc::statvfs(c_path.as_ptr(), st.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: statvfs succeeded, so it filled the struct.
    let st = unsafe { st.assume_init() };
    let frsize = (if st.f_frsize != 0 {
        st.f_frsize
    } else {
        st.f_bsize
    }) as u64;
    Some((
        (st.f_blocks as u64).saturating_mul(frsize),
        (st.f_bavail as u64).saturating_mul(frsize),
    ))
}

#[cfg(not(unix))]
fn host_space(_path: &std::path::Path) -> Option<(u64, u64)> {
    None
}

/// Fills the `struct InfoData` at `addr`. `host_dir` is a directory on
/// the volume being asked about, used for the capacity fields; `None`,
/// or a host that can't answer, gives the fixed fallback. The disk state
/// is `ID_WRITE_PROTECTED` when `host_dir` is read-only, so `Info` on a
/// lock answers for where that lock is -- a program checking before it
/// writes gets the right answer inside a read-only assign. A packet to
/// a volume's own port, which real `C:Info`'s table sends, asks about
/// the volume's root, so a read-only assign inside a writable volume
/// doesn't make the whole volume "Read Only" there.
///
/// `id_VolumeNode` points at the volume's `DosList` node
/// ([`crate::dosdevlist::volume_node`]): real `C:Info` takes the
/// volume's name from it. The volume is `volume` when the caller knows
/// it (a packet sent to the volume's own port), else the one `host_dir`
/// is on.
fn fill_info_data(
    dos: &mut crate::dosfile::DosState,
    heap: &mut crate::guestmem::GuestHeap,
    mem: &mut dyn AddressSpace,
    addr: u32,
    host_dir: Option<&std::path::Path>,
    volume: Option<String>,
) {
    let volume = volume.or_else(|| {
        let (dir, vfs) = host_dir.zip(dos.vfs.as_ref())?;
        let dir = if dir.is_dir() { dir } else { dir.parent()? };
        let path = vfs.amiga_path_for_host_dir(dir)?;
        Some(path.split_once(':')?.0.to_string())
    });
    let read_only = host_dir
        .zip(dos.vfs.as_ref())
        .is_some_and(|(dir, vfs)| vfs.is_read_only(dir));
    let node = volume.map_or(0, |name| {
        crate::dosdevlist::volume_node(heap, mem, dos, &name)
    });
    let (blocks, used, bytes_per_block) = host_dir
        .and_then(host_space)
        .map(|(total, avail)| scale_capacity(total, avail))
        .unwrap_or((FIXED_NUM_BLOCKS, 0, BYTES_PER_BLOCK));
    mem.write_u32(addr + ID_NUMSOFTERRORS_OFFSET, 0);
    mem.write_u32(addr + ID_UNITNUMBER_OFFSET, 0);
    let state = if read_only {
        ID_WRITE_PROTECTED
    } else {
        ID_VALIDATED
    };
    mem.write_u32(addr + ID_DISKSTATE_OFFSET, state);
    mem.write_u32(addr + ID_NUMBLOCKS_OFFSET, blocks);
    mem.write_u32(addr + ID_NUMBLOCKSUSED_OFFSET, used);
    mem.write_u32(addr + ID_BYTESPERBLOCK_OFFSET, bytes_per_block);
    mem.write_u32(addr + ID_DISKTYPE_OFFSET, ID_DOS_DISK);
    mem.write_u32(addr + ID_VOLUMENODE_OFFSET, bptr_from_addr(node));
    mem.write_u32(addr + ID_INUSE_OFFSET, 0);
}

/// Fills the `struct InfoData` at `addr` as a console handler does.
/// `id_DiskType` says what mode the console is in, `id_VolumeNode` is the
/// `Window` it is in and `id_InUse` its `console.device` `IORequest`
/// (both plain pointers); the rest is cleared. Measured on real Kickstart
/// 3.1, from `pr_ConsoleTask` and from the handle of `*`. The console here
/// is the host's terminal, so both pointers are `NULL`, as RKRM
/// `packet-documentation.md` gives for the window of a console on a
/// serial line.
fn fill_console_info(mem: &mut dyn AddressSpace, addr: u32, raw: bool) {
    for offset in (0..INFODATA_SIZE).step_by(4) {
        mem.write_u32(addr + offset, 0);
    }
    let mode = if raw { ID_RAW_CONSOLE } else { ID_CON_CONSOLE };
    mem.write_u32(addr + ID_DISKTYPE_OFFSET, mode);
}

/// A host directory on the volume named `name` (its root), for the
/// capacity query.
fn volume_host_dir(dos: &crate::dosfile::DosState, name: &str) -> Option<std::path::PathBuf> {
    dos.vfs
        .as_ref()?
        .find_volume(name)
        .map(|(_, root)| root.clone())
}

/// A host directory on the volume of `lock_bptr` (a lock, or `0` for the
/// current directory), for the capacity query.
fn lock_host_dir(dos: &crate::dosfile::DosState, lock_bptr: u32) -> Option<std::path::PathBuf> {
    if let Some(entry) = dos.locks.get(&addr_from_bptr(lock_bptr)) {
        return Some(entry.host_path.clone());
    }
    let vfs = dos.vfs.as_ref()?;
    vfs.resolve(vfs.cwd(), crate::vfs::ResolveMode::MustExist)
        .ok()
}

/// `ACTION_DISK_INFO`/`ACTION_INFO` to the volume `port` is the task of: fills
/// the `InfoData` at `info`. A volume mounted from a disk image answers from
/// its filesystem (issue #461); a host volume from its directory.
fn volume_info<C: Cpu>(ctx: &mut HandlerContext<'_, C>, port: u32, info: u32) -> (u32, u32) {
    let volume = crate::dosdevlist::volume_for_task_id(ctx.dos, port);
    if let Some(name) = volume.as_deref()
        && let Some(done) = ctx.dos.dev_info_named(ctx.heap, ctx.mem, name, info)
    {
        return done_to_result(done);
    }
    let dir = volume.as_deref().and_then(|v| volume_host_dir(ctx.dos, v));
    fill_info_data(ctx.dos, ctx.heap, ctx.mem, info, dir.as_deref(), volume);
    (DOSTRUE, 0)
}

/// A packet's `(dp_Res1, dp_Res2)` for a call that answered `Ok` or an error code.
fn done_to_result(done: Result<(), i32>) -> (u32, u32) {
    match done {
        Ok(()) => (DOSTRUE, 0),
        Err(code) => (DOSFALSE, code as u32),
    }
}

/// `DoPkt` (`D1` = port, `D2` = action, `D3`-`D7` = `arg1`-`arg5`).
///
/// The volume-info actions are answered here, gated on the port
/// naming a volume this runtime knows (see
/// `crate::dosdevlist::volume_for_task_id`); everything else is
/// handed to [`service_action`], the same dispatch a hand-built
/// packet reaches via `PutMsg`. Before issue #288 the fall-through
/// was a flat `ERROR_ACTION_NOT_KNOWN`, which made
/// `DoPkt(ACTION_LOCATE_OBJECT)` -- clib2's `lstat()` -- fail on every
/// file.
/// `D0` = `dp_Res1`; `IoErr()` set to `dp_Res2`.
fn do_pkt_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let port = ctx.cpu.data_register(DataRegister(1));
    let action = ctx.cpu.data_register(DataRegister(2));
    let arg1 = ctx.cpu.data_register(DataRegister(3));
    let arg2 = ctx.cpu.data_register(DataRegister(4));

    let arg3 = ctx.cpu.data_register(DataRegister(5));
    // D7 would be dp_Arg5, which no action this runtime services reads
    // (see action_reads_arg4), so it is deliberately not forwarded.
    let arg4 = ctx.cpu.data_register(DataRegister(6));

    let known_volume = crate::dosdevlist::volume_for_task_id(ctx.dos, port).is_some();
    let (res1, res2) = match action {
        ACTION_DISK_INFO if known_volume => volume_info(ctx, port, addr_from_bptr(arg1)),
        ACTION_INFO if known_volume => volume_info(ctx, port, addr_from_bptr(arg2)),
        // Every volume this runtime knows about is backed by a real
        // host directory, i.e. is always "a file system" -- see the
        // RKRM's own IsFileSystem() fallback note (crate::dosfs's
        // module docs) for why real dos.library ROM code sends this
        // packet directly rather than calling through a simpler
        // wrapper.
        ACTION_IS_FILESYSTEM if known_volume => (DOSTRUE, 0),
        // Everything else goes to the same dispatch a hand-built
        // packet reaches through PutMsg (issue #288): DoPkt is just
        // the library call that builds the packet for you, so it must
        // answer every action a handler does -- ACTION_LOCATE_OBJECT
        // above all, which is how clib2's lstat() takes a lock.
        //
        // Still gated on the port naming something that answers
        // packets here -- a volume's dol_Task, the filesystem handler
        // port every lock's fl_Task and open file's fh_Type point at
        // (what GetDeviceProc hands back in dvp_Port), or the console's.
        // A port this runtime has never heard of gets
        // ERROR_ACTION_NOT_KNOWN rather than silent service, so a guest that passes a bogus
        // port still learns something is wrong, as it would on real
        // hardware (where PutMsg to a non-port misbehaves outright).
        _ if known_volume || ctx.dos.is_host_handler_port(port) => {
            // A packet addressed to a *particular* volume's task with
            // no lock means "relative to that volume's root" -- the
            // port is the only thing naming the volume, and
            // `combine_lock_path(0, name)` would otherwise resolve the
            // name against the process's current directory, on
            // whatever volume that happens to be. Found in review of
            // issue #288: before this fall-through existed the answer
            // was ERROR_ACTION_NOT_KNOWN, so a silently *wrong* lock
            // is newly reachable rather than pre-existing.
            //
            // Handled by taking a real lock on that volume's root and
            // passing it as dp_Arg1, which is exactly what the caller
            // means (dp_Arg2 for the ACTION_SET_* packets, whose lock is
            // there and whose dp_Arg1 is unused); released again below, since the action's own
            // result (a new lock, for ACTION_LOCATE_OBJECT) is
            // independent of it.
            let mut root_lock = None;
            let mut args = [arg1, arg2, arg3, arg4];
            let lock_arg = match action {
                ACTION_SET_PROTECT | ACTION_SET_DATE | ACTION_SET_OWNER => 1,
                _ => 0,
            };
            if args[lock_arg] == 0
                && let Some(volume) = crate::dosdevlist::volume_for_task_id(ctx.dos, port)
            {
                // With no lock to be had on the volume root (it vanished
                // from under us), leave the argument alone and let the
                // action report its own failure.
                if let Ok(bptr) = ctx.dos.lock(
                    ctx.heap,
                    ctx.mem,
                    &format!("{volume}:"),
                    crate::doslock::SHARED_LOCK,
                ) {
                    root_lock = Some(addr_from_bptr(bptr));
                    args[lock_arg] = bptr;
                }
            }
            let outcome = service_action(ctx, port, action, args);
            if let Some(addr) = root_lock {
                ctx.dos.unlock(ctx.heap, addr);
            }
            match outcome? {
                ActionOutcome::Done(res1, res2) => (res1, res2),
                // The action blocked this task (a PIPE: read with
                // nothing in it). Registers belong to whatever runs
                // next, and this very DoPkt call is re-entered on
                // resume -- same contract as every other blocking
                // handler, so leave D0 alone.
                ActionOutcome::Switched => return Ok(()),
            }
        }
        _ => (DOSFALSE, ERROR_ACTION_NOT_KNOWN as u32),
    };

    ctx.dos.set_io_err(res2 as i32);
    ctx.cpu.set_data_register(DataRegister(0), res1);
    Ok(())
}

/// What [`service_action`] decided: a `(dp_Res1, dp_Res2)` pair, or
/// "this task is now blocked and the whole call will be re-entered
/// when it resumes" (a `PIPE:` read with nothing in it).
enum ActionOutcome {
    Done(u32, u32),
    Switched,
}

/// Services one packet *action*, given its arguments, and returns what
/// `dp_Res1`/`dp_Res2` should be.
///
/// Shared by both ways a guest can send a packet, which is the whole
/// point of it existing: [`handle_fs_packet`] (a hand-built packet
/// `PutMsg`'d to a handler port) and [`do_pkt_handler`] (`DoPkt`, the
/// library call that builds and sends one for you). `DoPkt` used to
/// have a three-arm match of its own -- the volume-info actions -- and
/// answered `ERROR_ACTION_NOT_KNOWN` to everything else, so a program
/// that locks a file by sending `ACTION_LOCATE_OBJECT` through `DoPkt`
/// got no lock and error 209 for a file that plainly existed (issue
/// #288). clib2's `lstat()` does exactly that, to learn whether a name
/// is a soft link, so every `lstat()` in a clib2 program failed. The
/// dispatch it needed was already here, reachable only through the
/// other door.
///
/// `port` is where the packet was sent. The console handler has a port of
/// its own, and only `ACTION_DISK_INFO` answers differently there.
fn service_action<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    port: u32,
    action: u32,
    args: [u32; 4],
) -> Result<ActionOutcome, DispatchError> {
    // Named rather than indexed so each arm reads the argument by its
    // documented number (`dp_Arg1`..`dp_Arg4`). No action this runtime
    // services reads past `dp_Arg4`; see [`action_reads_arg4`] for why
    // even that one is read conditionally.
    let [arg1, arg2, arg3, arg4] = args;

    let (res1, res2) = match action {
        // RKRM packet-documentation.md, ACTION_READ (82): Arg1 =
        // fh_Arg1, Arg2 = buffer (APTR), Arg3 = length; Res1 = bytes
        // read (0 legal at EOF) or -1 + Res2 on error.
        ACTION_READ if !crate::guestmem::guest_range_mapped(ctx.mem, arg2, u64::from(arg3)) => {
            (RESULT_ERROR, crate::dosfile::ERROR_BAD_NUMBER as u32)
        }
        ACTION_READ => {
            match match crate::dospipe::read(ctx, arg1, arg3 as usize, -1, "ACTION_READ")? {
                crate::dospipe::Outcome::Done(result) => result,
                // A PIPE: with nothing to read: the task is blocked and
                // PutMsg runs again, packet and all, once there is.
                crate::dospipe::Outcome::Switched => return Ok(ActionOutcome::Switched),
            } {
                Ok(data) => {
                    for (i, b) in data.iter().enumerate() {
                        ctx.mem.write_u8(arg2.wrapping_add(i as u32), *b);
                    }
                    (data.len() as u32, 0)
                }
                Err(code) => (RESULT_ERROR, code as u32),
            }
        }
        // ACTION_WRITE (87): same shape; Res1 = bytes written or -1.
        // The Output() default handle write goes through ctx.out, same
        // as the Write LVO handler (see HostHandle::Stdout's doc).
        ACTION_WRITE if !crate::guestmem::guest_range_mapped(ctx.mem, arg2, u64::from(arg3)) => {
            (RESULT_ERROR, crate::dosfile::ERROR_BAD_NUMBER as u32)
        }
        ACTION_WRITE => {
            let mut buf = vec![0u8; arg3 as usize];
            for (i, b) in buf.iter_mut().enumerate() {
                *b = ctx.mem.read_u8(arg2.wrapping_add(i as u32));
            }
            if ctx.dos.is_output_default(arg1) {
                match ctx.out.write_all(&buf) {
                    Ok(()) => (arg3, 0),
                    Err(e) => (RESULT_ERROR, crate::dosfile::map_io_error(&e) as u32),
                }
            } else {
                match crate::dospipe::write(ctx, arg1, &buf, -1, "ACTION_WRITE")? {
                    crate::dospipe::Outcome::Done(Ok(n)) => (n as u32, 0),
                    crate::dospipe::Outcome::Done(Err(code)) => (RESULT_ERROR, code as u32),
                    crate::dospipe::Outcome::Switched => return Ok(ActionOutcome::Switched),
                }
            }
        }
        // ACTION_SEEK (1008): Arg2 = offset, Arg3 = mode; Res1 =
        // previous position or -1.
        ACTION_SEEK => match ctx.dos.seek(arg1, arg2 as i32, arg3 as i32) {
            Ok(old) => (old as u32, 0),
            Err(code) => (RESULT_ERROR, code as u32),
        },
        // ACTION_END (1007): Res1 = boolean. Close of the
        // Input()/Output() defaults is the same documented no-op
        // success as the Close LVO's.
        ACTION_END => {
            if crate::dospipe::close(ctx, arg1) {
                (DOSTRUE, 0)
            } else {
                (DOSFALSE, ERROR_ACTION_NOT_KNOWN as u32)
            }
        }
        // ACTION_LOCATE_OBJECT (8): Arg1 = parent FileLock BPTR (0 =
        // volume root), Arg2 = BPTR to BSTR of the object name, Arg3 =
        // lock mode (SHARED_LOCK/EXCLUSIVE_LOCK). Res1 = BPTR to the
        // new FileLock, or 0 + Res2 on error -- *not* the -1 failure
        // convention the I/O actions above use: a lock's BPTR can
        // legitimately be any value, so "no lock" is reported the same
        // way Lock() itself reports it in D0 (0/NULL).
        ACTION_LOCATE_OBJECT => {
            let lock_addr = addr_from_bptr(arg1);
            let name_addr = addr_from_bptr(arg2);
            let name = crate::guestmem::guest_name(&read_bstr(ctx.mem, name_addr));
            match ctx
                .dos
                .locate_object(ctx.heap, ctx.mem, lock_addr, &name, arg3 as i32)
            {
                Ok(bptr) => (bptr, 0),
                Err(code) => (0, code as u32),
            }
        }
        // ACTION_FINDINPUT (1005, == MODE_OLDFILE) / ACTION_FINDOUTPUT
        // (1006, == MODE_NEWFILE) / ACTION_FINDUPDATE (1004, ==
        // MODE_READWRITE): Arg1 = BPTR to the caller's own FileHandle
        // (already allocated via AllocDosObject(DOS_FILEHANDLE)), Arg2
        // = BPTR to parent FileLock (0 = volume root), Arg3 = BPTR to
        // BSTR of the path. Res1 = boolean. The packet's own `action`
        // (== dp_Type) *is* the access mode to open with -- see the
        // consts' own docs for why that's not a coincidence.
        ACTION_FINDINPUT | ACTION_FINDOUTPUT | ACTION_FINDUPDATE => {
            let fh_addr = addr_from_bptr(arg1);
            let lock_addr = addr_from_bptr(arg2);
            let name_addr = addr_from_bptr(arg3);
            let name = crate::guestmem::guest_name(&read_bstr(ctx.mem, name_addr));
            match ctx
                .dos
                .open_into_handle(fh_addr, lock_addr, &name, action as i32)
            {
                Ok(()) => (DOSTRUE, 0),
                Err(code) => (DOSFALSE, code as u32),
            }
        }
        // ACTION_EXAMINE_FH (1034): Arg1 = fh_Arg1 of the FileHandle
        // being examined (a raw value, not a BPTR -- same convention
        // as ACTION_READ/WRITE/SEEK's own Arg1 above), Arg2 = APTR
        // (not BPTR) to a FileInfoBlock to fill, same raw-pointer
        // convention the ExamineFH LVO handler's own D2 uses. Res1 =
        // boolean.
        ACTION_EXAMINE_FH => match ctx.dos.examine_fh(ctx.mem, arg1, arg2) {
            Ok(()) => (DOSTRUE, 0),
            Err(code) => (DOSFALSE, code as u32),
        },
        // ACTION_READ_LINK (1024): Arg1 = BPTR to a FileLock the path
        // in Arg2 is relative to, Arg2 = APTR (*not* a BSTR -- the
        // RKRM is explicit this one's path argument differs from
        // every other packet's) to a NUL-terminated C string path,
        // Arg3 = APTR to a target buffer, Arg4 = buffer size. Res1 =
        // length of the resolved path on success, -1 if no soft link
        // is found at that path (the RKRM's own cited FFS convention:
        // ERROR_OBJECT_NOT_FOUND is "the right choice" there, see
        // packet-documentation.md's ACTION_READ_LINK section), or -2 +
        // ERROR_LINE_TOO_LONG if the buffer is too small.
        //
        // Reuses crate::doslock::DosState::read_link -- the same real
        // *host* symlink primitive issue #160 added for the
        // MakeLink/ReadLink library calls -- rather than fabricating a
        // second, hand-rolled "no symlinks" answer: a packet-level
        // caller gets a real resolved target if a host symlink exists
        // at that spot, and the documented clean failure otherwise.
        // This doesn't implement the RKRM's full multi-directory,
        // cross-assign soft-link scan (resolving a link buried in the
        // *middle* of a longer path, absolute-vs-relative link-target
        // merging) -- `read_link` only ever checks the exact
        // `(lock, path)` pair it's given, one component at a time,
        // which is also exactly how a real `ixemul.library`
        // `__plock()` calls this packet (issue #186's own text). No
        // corpus binary has needed more than that yet.
        ACTION_READ_LINK => {
            let lock_addr = addr_from_bptr(arg1);
            let path = crate::guestmem::guest_name(&read_c_string(ctx.mem, arg2));
            let buf = arg3;
            let size = arg4 as i32;
            match ctx.dos.read_link(lock_addr, &path) {
                Ok(target) => {
                    let capacity = (size - 1).max(0) as usize;
                    if target.len() > capacity {
                        (0xFFFF_FFFE, crate::dospattern::ERROR_LINE_TOO_LONG as u32)
                    } else {
                        for (i, b) in target.iter().enumerate() {
                            ctx.mem.write_u8(buf.wrapping_add(i as u32), *b);
                        }
                        ctx.mem.write_u8(buf.wrapping_add(target.len() as u32), 0);
                        (target.len() as u32, 0)
                    }
                }
                Err(_) => (RESULT_ERROR, ERROR_OBJECT_NOT_FOUND as u32),
            }
        }
        // ACTION_CREATE_DIR (22): Arg1 = parent lock, Arg2 = BSTR name.
        // Res1 = an exclusive lock on the new directory, or 0.
        ACTION_CREATE_DIR => match path_arg(ctx.dos, ctx.mem, arg1, arg2)
            .and_then(|path| ctx.dos.create_dir(ctx.heap, ctx.mem, &path))
        {
            Ok(bptr) => (bptr, 0),
            Err(code) => (DOSFALSE, code as u32),
        },
        // ACTION_DELETE_OBJECT (16): Arg1 = parent lock, Arg2 = BSTR
        // name. Res1 = boolean.
        ACTION_DELETE_OBJECT => bool_result(
            path_arg(ctx.dos, ctx.mem, arg1, arg2).and_then(|path| ctx.dos.delete_file(&path)),
        ),
        // ACTION_RENAME_OBJECT (17): Arg1/Arg2 = lock and BSTR name of
        // the object, Arg3/Arg4 = lock and BSTR name of the new name.
        // Res1 = boolean.
        ACTION_RENAME_OBJECT => {
            bool_result(path_arg(ctx.dos, ctx.mem, arg1, arg2).and_then(|old| {
                let new = path_arg(ctx.dos, ctx.mem, arg3, arg4)?;
                ctx.dos.rename(&old, &new)
            }))
        }
        // ACTION_SET_PROTECT (21): Arg1 unused, Arg2 = parent lock, Arg3
        // = BSTR name, Arg4 = protection mask. Res1 = boolean.
        ACTION_SET_PROTECT => {
            let mask = arg4;
            bool_result(
                path_arg(ctx.dos, ctx.mem, arg2, arg3)
                    .and_then(|path| crate::dosprotect::set_protection(ctx.dos, &path, mask)),
            )
        }
        // ACTION_SET_DATE (34): Arg1 unused, Arg2 = parent lock, Arg3 =
        // BSTR name, Arg4 = struct DateStamp*. Res1 = boolean.
        ACTION_SET_DATE => {
            let date_ptr = arg4;
            bool_result(path_arg(ctx.dos, ctx.mem, arg2, arg3).and_then(|path| {
                crate::dossetfiledate::set_file_date(ctx.dos, ctx.mem, &path, date_ptr)
            }))
        }
        // ACTION_SET_OWNER (1036): Arg1 unused, Arg2 = parent lock, Arg3
        // = BSTR name, Arg4 = owner (UID << 16 | GID). Res1 = boolean.
        // A disk-image volume stores it. Host volumes have no Amiga owner
        // to set, so there this succeeds for any object that exists (issue
        // #196, for ixemul.library), unlike the SetOwner() call, which
        // refuses an owner it can't keep (crate::dosowner).
        // A read-only volume (issue #455) refuses it, as it refuses every
        // other change.
        ACTION_SET_OWNER => bool_result(path_arg(ctx.dos, ctx.mem, arg2, arg3).and_then(|path| {
            if let Some(done) = ctx.dos.dev_set_owner(&path, arg4) {
                return done;
            }
            object_exists(ctx.dos, &path)?;
            object_writable(ctx.dos, &path)
        })),
        // ACTION_MAKE_LINK (1021): Arg1 = parent lock, Arg2 = BSTR name,
        // Arg3 = the target: a lock for a hard link, a C string for a
        // soft one, as Arg4 (LINK_HARD/LINK_SOFT) says. Res1 = boolean.
        ACTION_MAKE_LINK => {
            let soft = arg4 == LINK_SOFT;
            bool_result(path_arg(ctx.dos, ctx.mem, arg1, arg2).and_then(|path| {
                if soft {
                    let target = crate::guestmem::guest_name(&read_c_string(ctx.mem, arg3));
                    ctx.dos.make_link_soft(&path, &target)
                } else {
                    ctx.dos.make_link_hard(&path, addr_from_bptr(arg3))
                }
            }))
        }
        // ACTION_SET_FILE_SIZE (1022): Arg1 = fh_Arg1, Arg2 = offset,
        // Arg3 = mode, as for ACTION_SEEK. Res1 = the new size, or -1.
        ACTION_SET_FILE_SIZE => match ctx.dos.set_file_size(arg1, arg2 as i32, arg3 as i32) {
            Ok(size) => (size as u32, 0),
            Err(code) => (RESULT_ERROR, code as u32),
        },
        // To the console handler, the same packet asks about the console.
        ACTION_DISK_INFO if ctx.dos.is_console_port(port) => {
            let raw = crate::hostterm::stdin_is_raw();
            fill_console_info(ctx.mem, addr_from_bptr(arg1), raw);
            (DOSTRUE, 0)
        }
        // ACTION_DISK_INFO (25): Arg1 = BPTR to an InfoData. Res1 =
        // boolean. The same InfoData as DoPkt's (see the module docs);
        // the packet names no volume, so it describes the current
        // directory's.
        ACTION_DISK_INFO => {
            let dir = lock_host_dir(ctx.dos, 0);
            fill_info_data(
                ctx.dos,
                ctx.heap,
                ctx.mem,
                addr_from_bptr(arg1),
                dir.as_deref(),
                None,
            );
            (DOSTRUE, 0)
        }
        // ACTION_WAIT_CHAR (20): Arg1 = timeout in microseconds. Res1 =
        // whether a character arrived: the host terminal's answer when
        // stdin is one, never otherwise -- as for the WaitForChar call.
        // Not limited to the console's port: a program may send it to any
        // handle's, and there is only the host's console to mean.
        ACTION_WAIT_CHAR => {
            let ready = crate::hostterm::stdin_is_tty()
                && crate::hostterm::stdin_has_key(std::time::Duration::from_micros(u64::from(
                    arg1,
                )));
            (if ready { DOSTRUE } else { DOSFALSE }, 0)
        }
        // ACTION_SCREEN_MODE (994): Arg1 = the mode, as for SetMode (issue
        // #315): 1 puts the host terminal in raw mode, 0 and 2 in cooked.
        // As above, whichever port it was sent to. Without a
        // terminal there is none, so it is an action not known, as before.
        ACTION_SCREEN_MODE if crate::hostterm::stdin_is_tty() => {
            let raw = match arg1 {
                1 => Some(true),
                0 | 2 => Some(false),
                _ => None,
            };
            match raw.map_or(Ok(()), crate::hostterm::set_stdin_raw) {
                Ok(()) => (DOSTRUE, 0),
                Err(_) => (DOSFALSE, ERROR_ACTION_NOT_KNOWN as u32),
            }
        }
        // A handler answers an action it does not know with DOSFALSE:
        // RESULT_ERROR (-1) would read as DOSTRUE to a caller of a
        // boolean action, which would then believe it succeeded.
        _ => (DOSFALSE, ERROR_ACTION_NOT_KNOWN as u32),
    };

    Ok(ActionOutcome::Done(res1, res2))
}

/// Services one guest-sent file-I/O `DosPacket` and replies to it --
/// the host-side stand-in for a real filesystem handler process's
/// packet loop, called from [`crate::execlist`]'s `PutMsg` handler
/// whenever the destination `port` is one of
/// [`crate::dosfile::DosState`]'s two handler ports, the filesystem's and
/// the console's (one of which every non-`NIL:` `FileHandle`'s `fh_Type`
/// points at).
///
/// # Why `PutMsg`, not just `DoPkt`
///
/// Real programs bypass `Read()`/`Write()` (and `DoPkt`/`SendPkt`)
/// entirely and speak the packet protocol by hand: build a
/// `StandardPacket`, `PutMsg` its message to `fh_Type`, then
/// `WaitPort`/`GetMsg` the reply port. Found via the real SAS/C `sc`
/// compiler (issue #24): `sc1.library` does all of its source-file
/// reading and object-file writing this way -- with no host-side
/// handler behind `fh_Type`, its first read deadlocked waiting for a
/// reply that could never come. Servicing the packet *synchronously
/// inside `PutMsg`* -- reply already queued by the time `PutMsg`
/// returns -- makes the client's subsequent `GetMsg` succeed
/// immediately, so its `WaitPort` fallback path never needs to block
/// (`vamos` structures its own equivalent the same way, and the real
/// `sc` compiles successfully against it).
///
/// # Packet anatomy (RKRM `direct-packet-communication.md`)
///
/// "`mn_Node.ln_Name` of the exec message is (mis-)used to point to
/// the `DosPacket` and its `dp_Link` element points back to the
/// message"; the reply goes to `dp_Port`, and `mn_ReplyPort` is
/// explicitly not part of the protocol. The reply itself mirrors real
/// `ReplyPkt()`: fill `dp_Res1`/`dp_Res2`, send the message to
/// `dp_Port` (`ln_Type` set to `NT_REPLYMSG`, matching what an exec
/// message that has been replied looks like).
///
/// # Actions
///
/// `ACTION_READ`/`ACTION_WRITE`/`ACTION_SEEK`/`ACTION_END` -- the four
/// packet-level faces of `Read`/`Write`/`Seek`/`Close`, each routed to
/// the same [`crate::dosfile::DosState`] backing the wrapper LVOs use
/// (`dp_Arg1` echoes `fh_Arg1`, which this runtime sets to the handle
/// struct's own guest address -- see `dosfile.rs`'s `FH_ARG1_OFFSET`
/// doc -- so the lookup is direct). A write to the `Output()` default
/// handle goes through [`HandlerContext::out`], same special case as
/// the `Write` LVO handler. Anything else gets `dp_Res1 = -1` /
/// `dp_Res2 = ERROR_ACTION_NOT_KNOWN`, the real, documented "handler
/// doesn't implement this packet" convention (RKRM
/// `packet-documentation.md`'s own `ACTION_SEEK` note: "set `dp_Res1`
/// to -1 -- *and not 0* -- and `dp_Res2` to `ERROR_ACTION_NOT_KNOWN`").
pub fn handle_fs_packet<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    port: u32,
    msg: u32,
) -> Result<(), DispatchError> {
    let pkt = ctx.mem.read_u32(msg + crate::execlist::LN_NAME);
    let action = ctx.mem.read_u32(pkt + DP_TYPE);
    let args = [
        ctx.mem.read_u32(pkt + DP_ARG1),
        ctx.mem.read_u32(pkt + DP_ARG2),
        ctx.mem.read_u32(pkt + DP_ARG3),
        // Only for the actions that use it -- see action_reads_arg4.
        if action_reads_arg4(action) {
            ctx.mem.read_u32(pkt + DP_ARG4)
        } else {
            0
        },
    ];
    let arg1 = args[0];
    let (res1, res2) = match service_action(ctx, port, action, args)? {
        ActionOutcome::Done(res1, res2) => (res1, res2),
        ActionOutcome::Switched => return Ok(()),
    };

    ctx.mem.write_u32(pkt + DP_RES1, res1);
    ctx.mem.write_u32(pkt + DP_RES2, res2);
    *ctx.call_detail = Some(format!(
        "DosPacket action {action} (fh_Arg1 {arg1:#x}) -> Res1 {res1:#x}"
    ));

    let reply_port = ctx.mem.read_u32(pkt + DP_PORT);
    crate::execlist::put_msg_impl(ctx.mem, reply_port, msg, crate::execlist::NT_REPLYMSG);
    // A DoPkt/SendPkt client may `Wait(1 << mp_SigBit)` on its reply port
    // instead of `WaitPort`ing it.
    crate::execlist::signal_port_task(ctx.mem, ctx.tasks, reply_port);
    Ok(())
}

/// `ReplyPkt` (`D1` = `struct DosPacket*`, `D2` = `dp_Res1`, `D3` =
/// `dp_Res2`): sends a packet back to whoever sent it (issue #20: the
/// Shell replies its startup packet as it ends). The results are stored,
/// the packet's `dp_Port` -- the reply port the sender named -- is where
/// its message (`dp_Link`) goes, and `dp_Port` is then set to the
/// replier's own process port, as the real call does so the receiver can
/// tell who answered and reply in turn. `D0` is the port it was sent to.
fn reply_pkt_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    const DP_LINK: u32 = 0;
    let pkt = ctx.cpu.data_register(DataRegister(1));
    let res1 = ctx.cpu.data_register(DataRegister(2));
    let res2 = ctx.cpu.data_register(DataRegister(3));
    let reply_port = ctx.mem.read_u32(pkt + DP_PORT);
    let msg = ctx.mem.read_u32(pkt + DP_LINK);

    ctx.mem.write_u32(pkt + DP_RES1, res1);
    ctx.mem.write_u32(pkt + DP_RES2, res2);
    ctx.mem.write_u32(
        pkt + DP_PORT,
        ctx.current_task + crate::exectask::PR_MSGPORT_OFFSET,
    );
    if reply_port != 0 && msg != 0 {
        ctx.mem.write_u32(msg + crate::execlist::LN_NAME, pkt);
        crate::execlist::put_msg_impl(ctx.mem, reply_port, msg, crate::execlist::NT_REPLYMSG);
        crate::execlist::signal_port_task(ctx.mem, ctx.tasks, reply_port);
    }
    ctx.cpu.set_data_register(DataRegister(0), reply_port);
    Ok(())
}

/// `Info` (`D1` = lock `BPTR`, `D2` = `struct InfoData*`, longword
/// aligned). `D0` = `DOSTRUE`. Fills the same `InfoData` as
/// `ACTION_DISK_INFO` (see the module docs), describing the volume the
/// lock is on. Found needed running an ixemul.library program (issue #196),
/// which calls it when it resolves a path through the root, `/`.
fn info_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let lock = ctx.cpu.data_register(DataRegister(1));
    let info = ctx.cpu.data_register(DataRegister(2));
    let lock_addr = crate::guestmem::addr_from_bptr(lock);
    if let Some(done) = ctx.dos.dev_info(ctx.heap, ctx.mem, lock_addr, info) {
        let ok = done.is_ok();
        if let Err(code) = done {
            ctx.dos.set_io_err(code);
        }
        ctx.cpu
            .set_data_register(DataRegister(0), if ok { DOSTRUE } else { 0 });
        return Ok(());
    }
    let dir = lock_host_dir(ctx.dos, lock);
    fill_info_data(ctx.dos, ctx.heap, ctx.mem, info, dir.as_deref(), None);
    ctx.cpu.set_data_register(DataRegister(0), DOSTRUE);
    Ok(())
}

/// Registers `DoPkt` and `Info` onto [`DOS_LIBRARY_BASE`], looked up by name
/// through [`DOS_LVOS`]. Called from [`crate::dispatch::Runtime::new`]
/// alongside the other `dos.library` registrations.
pub fn register_dospkt_handlers<C: Cpu + 'static>(
    table: &mut LibraryTable<C>,
    mem: &mut C::Memory,
) {
    table
        .register_by_name(
            mem,
            DOS_LIBRARY_BASE,
            DOS_LVOS,
            "dos.library",
            "DoPkt",
            do_pkt_handler::<C>,
        )
        .unwrap_or_else(|e| panic!("DoPkt should be in DOS_LVOS: {e}"));
    table
        .register_by_name(
            mem,
            DOS_LIBRARY_BASE,
            DOS_LVOS,
            "dos.library",
            "Info",
            info_handler::<C>,
        )
        .unwrap_or_else(|e| panic!("Info should be in DOS_LVOS: {e}"));
    table
        .register_by_name(
            mem,
            DOS_LIBRARY_BASE,
            DOS_LVOS,
            "dos.library",
            "ReplyPkt",
            reply_pkt_handler::<C>,
        )
        .unwrap_or_else(|e| panic!("ReplyPkt should be in DOS_LVOS: {e}"));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{M68kCpu, TRAP_TABLE_END};
    use crate::dispatch::{Runtime, StartConfig};
    use crate::memory::FlatMemory;
    use crate::vfs::{Vfs, VfsConfig};
    use std::path::PathBuf;

    fn move_imm_to_d(n: u16) -> u16 {
        0x203C | (n << 9)
    }
    fn jsr_disp16(an: u16) -> u16 {
        0x4EA8 | an
    }
    const RTS: u16 = 0x4E75;
    const MOVE_L_D0_D1: u16 = 0x2200;

    fn push_move_imm_to_d(words: &mut Vec<u16>, dn: u16, imm: u32) {
        words.push(move_imm_to_d(dn));
        words.push((imm >> 16) as u16);
        words.push(imm as u16);
    }
    fn push_jsr(words: &mut Vec<u16>, an: u16, disp: i32) {
        words.push(jsr_disp16(an));
        words.push(disp as u16);
    }
    fn load_words(mem: &mut FlatMemory, addr: u32, words: &[u16]) {
        let mut offset = addr;
        for &w in words {
            mem.write_u16(offset, w);
            offset += 2;
        }
    }

    // --- issue #186's end-to-end test needs a handful of opcodes none
    // of the existing helpers cover (register-to-register moves other
    // than D0->D1, address-register loads, and absolute-address
    // load/store) -- each derived by hand from the 68000 PRM's MOVE/
    // shift encoding tables and cross-checked against an existing,
    // already-passing instruction in this same file (noted per
    // function) rather than trusted blind.

    /// `MOVE.L Dsrc,Ddst` (register direct to register direct). Cross-
    /// checked against the existing `MOVE_L_D0_D1` constant (`0x2200`):
    /// `move_reg_to_reg(1, 0) == 0x2200`.
    fn move_reg_to_reg(dst: u16, src: u16) -> u16 {
        0x2000 | (dst << 9) | src
    }
    /// `MOVEA.L Dsrc,Adst`. Cross-checked against
    /// `run_packet_program`'s own `0x2640` ("MOVEA.L D0,A3"):
    /// `movea_reg(3, 0) == 0x2640`.
    fn movea_reg(dst_a: u16, src_d: u16) -> u16 {
        0x2040 | (dst_a << 9) | src_d
    }
    /// `MOVEA.L #imm,Adst` (`imm` follows as two words, hi then lo).
    /// Cross-checked against `run_packet_program`'s own `0x227C`/
    /// `0x207C` ("MOVEA.L #MSG,A1"/"MOVEA.L #RPORT,A0"):
    /// `movea_imm(1) == 0x227C`, `movea_imm(0) == 0x207C`.
    fn movea_imm(dst_a: u16) -> u16 {
        0x207C | (dst_a << 9)
    }
    /// `MOVE.L (disp,Asrc),Ddst` (`disp` follows as one word). Cross-
    /// checked against the disk-info test's own `0x2228` ("MOVE.L
    /// (8,A0),D1"): `move_disp_to_d(1, 0) == 0x2228`.
    fn move_disp_to_d(dst_d: u16, src_a: u16) -> u16 {
        0x2028 | (dst_d << 9) | src_a
    }
    /// `MOVE.L Dsrc,(xxx).L` (the absolute address follows as two
    /// words, hi then lo). Cross-checked against
    /// `run_packet_program`'s own `0x23EB` ("MOVE.L (36,A3),(xxx).L" --
    /// same destination-EA bits, different source EA): both encode
    /// destination mode 7/register 1 (absolute long) in bits 11-6.
    fn move_d_to_abs(src_d: u16) -> u16 {
        0x23C0 | src_d
    }
    /// `MOVE.L (xxx).L,Ddst` (the absolute address follows as two
    /// words, hi then lo) -- the mirror image of [`move_d_to_abs`]:
    /// same mode-7/register-1 "absolute long" encoding, now in the
    /// *source* EA bits instead of the destination's.
    fn move_abs_to_d(dst_d: u16) -> u16 {
        0x2039 | (dst_d << 9)
    }
    /// `LSR.L #2,Ddst` (converts a guest heap address to the `BPTR`
    /// it's shifted by, the same relationship [`crate::guestmem::
    /// bptr_from_addr`] computes host-side). Cross-checked against the
    /// disk-info test's sibling instruction `0xE580` ("ASL.L #2,D0"):
    /// identical count/size/immediate bits, only the direction bit (set
    /// here for *right*, there for *left*) and the AS/LS type bits
    /// differ.
    fn lsr_l_2_d(dst_d: u16) -> u16 {
        0xE488 | dst_d
    }
    fn push_word_pair(words: &mut Vec<u16>, value: u32) {
        words.push((value >> 16) as u16);
        words.push(value as u16);
    }

    /// Sanity-checks the hand-derived opcode helpers above against
    /// instructions this file's own, already-passing tests use
    /// elsewhere -- catches an encoding mistake here before it can
    /// manifest as a confusing failure in the real end-to-end test
    /// below.
    #[test]
    fn opcode_helpers_match_known_good_instructions() {
        assert_eq!(move_reg_to_reg(1, 0), MOVE_L_D0_D1, "move.l d0,d1");
        assert_eq!(movea_reg(3, 0), 0x2640, "movea.l d0,a3");
        assert_eq!(movea_imm(1), 0x227C, "movea.l #imm,a1");
        assert_eq!(movea_imm(0), 0x207C, "movea.l #imm,a0");
        assert_eq!(move_disp_to_d(1, 0), 0x2228, "move.l (8,a0),d1");
    }

    /// Runs `ACTION_DISK_INFO` through `DoPkt` to the `SYS:` volume's
    /// own task (`SYS:` on `/tmp`, read-only if `read_only`), returning
    /// the runtime and the `InfoData`'s address.
    fn disk_info_via_a_real_volumes_task(read_only: bool) -> (Runtime<M68kCpu>, u32) {
        // LockDosList(LDF_VOLUMES) -> D0 = header
        // D1 = header; D2 = LDF_VOLUMES
        // NextDosEntry -> D0 = entry
        // D1 = dol_Task, read out of the found entry via MOVE.L
        // (8,A0),D1 (dol_Task is at struct offset 8 -- see
        // crate::dosdevlist's module docs).
        let mut words = Vec::new();
        push_move_imm_to_d(&mut words, 1, 0x8); // LDF_VOLUMES
        push_jsr(&mut words, 6, -654); // LockDosList(a6)
        words.push(MOVE_L_D0_D1); // D1 = header
        push_move_imm_to_d(&mut words, 2, 0x8); // LDF_VOLUMES
        push_jsr(&mut words, 6, -690); // NextDosEntry(a6) -> D0 = entry
        words.push(0x2040); // MOVEA.L D0,A0 (entry addr)
        words.push(0x2228); // MOVE.L (8,A0),D1 (dol_Task)
        words.push(8); // displacement

        push_move_imm_to_d(&mut words, 2, ACTION_DISK_INFO);
        let infodata_idx = words.len();
        push_move_imm_to_d(&mut words, 3, 0); // D3 = InfoData addr (patched)
        push_jsr(&mut words, 6, -240); // DoPkt(a6)
        words.push(RTS);

        // BPTRs can only address 4-byte-aligned locations (the low 2
        // bits are shifted away) -- round up.
        let infodata_addr = (TRAP_TABLE_END + (words.len() as u32) * 2 + 3) & !3;
        let infodata_bptr = crate::guestmem::bptr_from_addr(infodata_addr);
        words[infodata_idx + 1] = (infodata_bptr >> 16) as u16;
        words[infodata_idx + 2] = infodata_bptr as u16;

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, TRAP_TABLE_END, &words);

        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry: TRAP_TABLE_END,
                load_end: infodata_addr + 64,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        let vfs = Vfs::new(VfsConfig {
            volumes: vec![("SYS".to_string(), PathBuf::from("/tmp"))],
            assigns: vec![],
            auto_assign_root: None,
            cwd: "SYS:".to_string(),
            read_only: if read_only {
                vec!["SYS".to_string()]
            } else {
                Vec::new()
            },
            ..Default::default()
        })
        .expect("build vfs");
        rt.set_vfs(vfs);

        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, DOSTRUE as i32, "ACTION_DISK_INFO should succeed");
        (rt, infodata_addr)
    }

    #[test]
    fn end_to_end_action_disk_info_via_a_real_volumes_task() {
        let (rt, infodata_addr) = disk_info_via_a_real_volumes_task(false);
        assert_eq!(
            rt.memory().read_u32(infodata_addr + ID_DISKSTATE_OFFSET),
            ID_VALIDATED
        );
        assert_eq!(
            rt.memory().read_u32(infodata_addr + ID_DISKTYPE_OFFSET),
            ID_DOS_DISK
        );
        // The volume is rooted at /tmp: its capacity is the host's
        // (or the fixed fallback where the host can't be asked).
        let expected = host_space(std::path::Path::new("/tmp"))
            .map(|(total, avail)| scale_capacity(total, avail).0)
            .unwrap_or(FIXED_NUM_BLOCKS);
        assert_eq!(
            rt.memory().read_u32(infodata_addr + ID_NUMBLOCKS_OFFSET),
            expected
        );
        // id_VolumeNode names the volume, as real C:Info reads it.
        let node = addr_from_bptr(rt.memory().read_u32(infodata_addr + ID_VOLUMENODE_OFFSET));
        assert_ne!(node, 0);
        let name_bptr = rt.memory().read_u32(node + 40);
        assert_eq!(read_bstr(rt.memory(), addr_from_bptr(name_bptr)), b"SYS");
    }

    #[test]
    fn info_answers_for_where_the_lock_is_inside_a_read_only_assign() {
        let tmp = TempDir::new("ro-assign-info");
        std::fs::create_dir(tmp.path.join("Libs")).unwrap();
        let vfs = Vfs::new(VfsConfig {
            volumes: vec![("SYS".to_string(), tmp.path.clone())],
            assigns: vec![("LIBS".to_string(), vec!["SYS:Libs".to_string()])],
            cwd: "SYS:".to_string(),
            read_only: vec!["LIBS".to_string()],
            ..Default::default()
        })
        .expect("build vfs");
        let mut dos = crate::dosfile::DosState::new(Some(vfs));
        let mut heap = crate::guestmem::GuestHeap::new(0x1000, 0x4000);
        let mut mem = FlatMemory::new(0x8000);
        let libs = tmp.path.join("Libs");
        fill_info_data(&mut dos, &mut heap, &mut mem, 0x6000, Some(&libs), None);
        assert_eq!(
            mem.read_u32(0x6000 + ID_DISKSTATE_OFFSET),
            ID_WRITE_PROTECTED
        );
        assert_ne!(mem.read_u32(0x6000 + ID_VOLUMENODE_OFFSET), 0);
        // The volume as a whole -- C:Info's table -- is writable.
        let root = tmp.path.clone();
        let sys = Some("SYS".to_string());
        fill_info_data(&mut dos, &mut heap, &mut mem, 0x6000, Some(&root), sys);
        assert_eq!(mem.read_u32(0x6000 + ID_DISKSTATE_OFFSET), ID_VALIDATED);
    }

    #[test]
    fn a_read_only_volume_reports_itself_write_protected() {
        let (rt, infodata_addr) = disk_info_via_a_real_volumes_task(true);
        assert_eq!(
            rt.memory().read_u32(infodata_addr + ID_DISKSTATE_OFFSET),
            ID_WRITE_PROTECTED
        );
    }

    /// Runs `DoPkt(port = the SYS: volume's dol_Task, ACTION_LOCATE_OBJECT,
    /// arg1 = 0, arg2 = BPTR to a BSTR of `name`, arg3 = SHARED_LOCK)`
    /// over a VFS rooted at `root`, returning `(D0, IoErr)`.
    fn run_do_pkt_locate(root: &std::path::Path, name: &[u8]) -> (i32, i32) {
        run_do_pkt_locate_in(root, "SYS:", name)
    }

    /// As [`run_do_pkt_locate`], with the process's current directory
    /// set to `cwd` -- so a test can tell "resolved at the volume root"
    /// apart from "resolved at the current directory".
    fn run_do_pkt_locate_in(root: &std::path::Path, cwd: &str, name: &[u8]) -> (i32, i32) {
        let access = crate::doslock::SHARED_LOCK as u32;
        run_do_pkt_in(
            root,
            cwd,
            ACTION_LOCATE_OBJECT,
            [Some(0), None, Some(access), Some(0)],
            name,
        )
    }

    /// `DoPkt(SYS:'s port, action, args...)`, with the BSTR `name` for the
    /// argument that is `None`: `dp_Res1` and `IoErr()`.
    fn run_do_pkt_in(
        root: &std::path::Path,
        cwd: &str,
        action: u32,
        args: [Option<u32>; 4],
        name: &[u8],
    ) -> (i32, i32) {
        let mut words = Vec::new();
        // D1 = the volume handler's port, via the DosList (same walk
        // the ACTION_DISK_INFO test above uses).
        push_move_imm_to_d(&mut words, 1, 0x8); // LDF_VOLUMES
        push_jsr(&mut words, 6, -654); // LockDosList
        words.push(MOVE_L_D0_D1);
        push_move_imm_to_d(&mut words, 2, 0x8);
        push_jsr(&mut words, 6, -690); // NextDosEntry -> D0 = entry
        words.push(0x2040); // MOVEA.L D0,A0
        words.push(0x2228); // MOVE.L (8,A0),D1  -- dol_Task
        words.push(8);

        push_move_imm_to_d(&mut words, 2, action);
        let mut name_idx = 0;
        for (reg, arg) in (3..).zip(args) {
            if arg.is_none() {
                name_idx = words.len(); // the BPTR to the BSTR (patched)
            }
            push_move_imm_to_d(&mut words, reg, arg.unwrap_or(0));
        }
        push_jsr(&mut words, 6, -240); // DoPkt(a6)
        // Stash the lock, then IoErr, in two known cells: there is no
        // host-side accessor for the guest's registers after the run.
        let lock_cell_idx = words.len();
        words.push(0x23C0); // MOVE.L D0,(xxx).L -- the lock (patched)
        words.extend_from_slice(&[0, 0]);
        push_jsr(&mut words, 6, -132); // IoErr(a6) -> D0
        let err_cell_idx = words.len();
        words.push(0x23C0); // MOVE.L D0,(xxx).L -- IoErr (patched)
        words.extend_from_slice(&[0, 0]);
        words.push(RTS);

        let bstr_addr = (TRAP_TABLE_END + (words.len() as u32) * 2 + 3) & !3;
        let bptr = crate::guestmem::bptr_from_addr(bstr_addr);
        words[name_idx + 1] = (bptr >> 16) as u16;
        words[name_idx + 2] = bptr as u16;
        let lock_cell = bstr_addr + 64;
        let err_cell = lock_cell + 4;
        words[lock_cell_idx + 1] = (lock_cell >> 16) as u16;
        words[lock_cell_idx + 2] = lock_cell as u16;
        words[err_cell_idx + 1] = (err_cell >> 16) as u16;
        words[err_cell_idx + 2] = err_cell as u16;

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, TRAP_TABLE_END, &words);
        crate::guestmem::write_bstr(&mut mem, bstr_addr, name);

        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry: TRAP_TABLE_END,
                load_end: err_cell + 64,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        rt.set_vfs(
            Vfs::new(VfsConfig {
                volumes: vec![("SYS".to_string(), root.to_path_buf())],
                assigns: vec![],
                auto_assign_root: None,
                cwd: cwd.to_string(),
                ..Default::default()
            })
            .expect("build vfs"),
        );
        let mut out = Vec::new();
        rt.run(&mut out, None).expect("run should succeed");
        (
            rt.memory().read_u32(lock_cell) as i32,
            rt.memory().read_u32(err_cell) as i32,
        )
    }

    #[test]
    fn do_pkt_locate_object_returns_a_real_lock() {
        // Issue #288: DoPkt had a three-arm match of its own and
        // answered ERROR_ACTION_NOT_KNOWN (209) to everything else, so
        // locking a file this way -- what clib2's lstat() does, to
        // learn whether a name is a soft link -- failed for a file that
        // plainly existed. It now shares one dispatch with the
        // PutMsg path.
        let dir = TempDir::new("dopkt-locate");
        std::fs::write(dir.path.join("there.txt"), b"x").unwrap();
        let (lock, _io_err) = run_do_pkt_locate(&dir.path, b"there.txt");
        assert_ne!(lock, 0, "a file that exists must yield a lock");
    }

    #[test]
    fn do_pkt_locate_object_reports_not_found_rather_than_action_not_known() {
        let dir = TempDir::new("dopkt-locate-missing");
        let (lock, io_err) = run_do_pkt_locate(&dir.path, b"missing.txt");
        assert_eq!(lock, 0, "no lock for a file that isn't there");
        assert_eq!(
            io_err,
            crate::dosfile::ERROR_OBJECT_NOT_FOUND,
            "205, not 209 (ERROR_ACTION_NOT_KNOWN) -- the handler knows \
             this action perfectly well, the object just isn't there"
        );
    }

    #[test]
    fn do_pkt_with_no_lock_on_a_volume_port_resolves_at_that_volumes_root() {
        // Found in review: the port is the only thing naming the
        // volume, so dp_Arg1 == 0 means "that volume's root". Without
        // this, combine_lock_path(0, name) resolved the name against
        // the process's current directory instead -- a silently wrong
        // lock, newly reachable once DoPkt stopped answering
        // ERROR_ACTION_NOT_KNOWN to everything.
        //
        // The VFS here puts SYS: at the temp dir with the CWD one
        // level down, so a bare name resolves differently depending on
        // which of the two the lookup starts from.
        let dir = TempDir::new("dopkt-zero-lock");
        std::fs::create_dir(dir.path.join("work")).unwrap();
        std::fs::write(dir.path.join("at-root.txt"), b"x").unwrap();
        std::fs::write(dir.path.join("work/in-cwd.txt"), b"x").unwrap();

        let (lock, io_err) = run_do_pkt_locate_in(&dir.path, "SYS:work", b"at-root.txt");
        assert_ne!(
            lock, 0,
            "a zero lock on the SYS: port means SYS:, not the current dir \
             (IoErr {io_err})"
        );
        let (cwd_lock, _) = run_do_pkt_locate_in(&dir.path, "SYS:work", b"in-cwd.txt");
        assert_eq!(
            cwd_lock, 0,
            "...and so a file that only exists in the current dir is not found"
        );
    }

    #[test]
    fn do_pkt_set_protect_with_a_zero_lock_is_relative_to_the_ports_volume() {
        // The ACTION_SET_* packets have their lock in dp_Arg2, so a zero
        // one there means the root too, not the current directory.
        let dir = TempDir::new("dopkt-set-zero-lock");
        std::fs::create_dir(dir.path.join("work")).unwrap();
        std::fs::write(dir.path.join("f.txt"), b"x").unwrap();
        std::fs::write(dir.path.join("work/f.txt"), b"x").unwrap();
        let (res1, _) = run_do_pkt_in(
            &dir.path,
            "SYS:work",
            ACTION_SET_PROTECT,
            [Some(0), Some(0), None, Some(0x10)],
            b"f.txt",
        );
        assert_eq!(res1 as u32, DOSTRUE);
        let at_root = crate::dosmeta::read_sidecar(&dir.path.join("f.txt"));
        assert_eq!(at_root.map(|m| m.prot), Some(0x10));
        assert!(crate::dosmeta::read_sidecar(&dir.path.join("work/f.txt")).is_none());
    }

    #[test]
    fn do_pkt_locate_object_accepts_a_device_qualified_name() {
        // A handler takes the name with or without the device part:
        // dos.library passes it through as written, and a handler skips
        // up to the first ':'. Against a lock on the volume root that
        // used to build "SYS:SYS:f" and fail with
        // ERROR_INVALID_COMPONENT_NAME.
        let dir = TempDir::new("dopkt-locate-qualified");
        std::fs::write(dir.path.join("there.txt"), b"x").unwrap();
        let (lock, _io_err) = run_do_pkt_locate(&dir.path, b"SYS:there.txt");
        assert_ne!(lock, 0, "the device part must not break the lookup");
    }

    #[test]
    fn end_to_end_action_is_filesystem_succeeds_for_a_known_volume() {
        // LockDosList(LDF_VOLUMES) -> D0 = header; NextDosEntry -> D0 =
        // entry; D1 = dol_Task (offset 8); D2 = ACTION_IS_FILESYSTEM.
        let mut words = Vec::new();
        push_move_imm_to_d(&mut words, 1, 0x8); // LDF_VOLUMES
        push_jsr(&mut words, 6, -654); // LockDosList(a6)
        words.push(MOVE_L_D0_D1); // D1 = header
        push_move_imm_to_d(&mut words, 2, 0x8); // LDF_VOLUMES
        push_jsr(&mut words, 6, -690); // NextDosEntry(a6) -> D0 = entry
        words.push(0x2040); // MOVEA.L D0,A0
        words.push(0x2228); // MOVE.L (8,A0),D1 (dol_Task)
        words.push(8);
        push_move_imm_to_d(&mut words, 2, ACTION_IS_FILESYSTEM);
        push_jsr(&mut words, 6, -240); // DoPkt(a6)
        words.push(RTS);

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, TRAP_TABLE_END, &words);
        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry: TRAP_TABLE_END,
                load_end: TRAP_TABLE_END + (words.len() as u32) * 2 + 0x100,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        let vfs = Vfs::new(VfsConfig {
            volumes: vec![("SYS".to_string(), PathBuf::from("/tmp"))],
            assigns: vec![],
            auto_assign_root: None,
            cwd: "SYS:".to_string(),
            ..Default::default()
        })
        .expect("build vfs");
        rt.set_vfs(vfs);

        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, DOSTRUE as i32);
    }

    #[test]
    fn end_to_end_unknown_port_fails_with_action_not_known() {
        let mut words = Vec::new();
        push_move_imm_to_d(&mut words, 1, 0x1234); // unrecognized port
        push_move_imm_to_d(&mut words, 2, ACTION_DISK_INFO);
        push_move_imm_to_d(&mut words, 3, 0);
        push_jsr(&mut words, 6, -240); // DoPkt(a6)
        words.push(RTS);

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, TRAP_TABLE_END, &words);
        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry: TRAP_TABLE_END,
                load_end: TRAP_TABLE_END + (words.len() as u32) * 2 + 0x100,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, DOSFALSE as i32);
    }

    // --- Packet-level file I/O via raw PutMsg (handle_fs_packet) ---

    struct TempDir {
        path: std::path::PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let pid = std::process::id();
            let path = std::env::temp_dir().join(format!("volamos-dospkt-test-{tag}-{pid}-{n}"));
            std::fs::create_dir_all(&path).expect("create temp dir");
            TempDir { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    /// Builds and runs the raw packet-I/O guest program `sc1.library`'s
    /// own idiom distills to (issue #24): `Open` a file, read `fh_Type`
    /// and `fh_Arg1` straight off the returned `FileHandle`, finish a
    /// pre-built `DosPacket` with them, `PutMsg` its message to
    /// `fh_Type`, then `GetMsg` the packet's reply port. Returns
    /// `(exit_code, mem, pkt, msg, buf)` for the caller to assert on --
    /// the packet's static fields (`dp_Type`/`dp_Arg2`/`dp_Arg3`) come
    /// from `action`/`arg3`, so each test drives a different action
    /// through the identical guest code path.
    fn run_packet_program(
        dir: &TempDir,
        action: u32,
        arg3: u32,
    ) -> (i32, Runtime<M68kCpu>, u32, u32, u32) {
        let mut words = Vec::new();
        let name_idx = words.len();
        push_move_imm_to_d(&mut words, 1, 0); // D1 = name (patched)
        push_move_imm_to_d(&mut words, 2, 1005); // D2 = MODE_OLDFILE
        push_jsr(&mut words, 6, -30); // Open(a6) -> D0 = BPTR
        words.push(0xE580); // ASL.L #2,D0 (BPTR -> address)
        words.push(0x2640); // MOVEA.L D0,A3 (handle addr)
        let arg1_idx = words.len();
        words.push(0x23EB); // MOVE.L (36,A3),(xxx).L -- dp_Arg1 = fh_Arg1
        words.push(36);
        words.push(0); // dest hi (patched)
        words.push(0); // dest lo (patched)
        words.push(0x206B); // MOVEA.L (8,A3),A0 -- A0 = fh_Type
        words.push(8);
        let msg_idx = words.len();
        words.push(0x227C); // MOVEA.L #MSG,A1 (patched)
        words.push(0);
        words.push(0);
        words.push(0x2C7C); // MOVEA.L #EXEC_LIBRARY_BASE,A6
        words.push((crate::dispatch::EXEC_LIBRARY_BASE >> 16) as u16);
        words.push(crate::dispatch::EXEC_LIBRARY_BASE as u16);
        push_jsr(&mut words, 6, -366); // PutMsg(a6)
        let rport_idx = words.len();
        words.push(0x207C); // MOVEA.L #RPORT,A0 (patched)
        words.push(0);
        words.push(0);
        push_jsr(&mut words, 6, -372); // GetMsg(a6) -> D0 = reply msg or 0
        words.push(RTS);

        let data = (TRAP_TABLE_END + (words.len() as u32) * 2 + 3) & !3;
        let (name, pkt, msg, rport, buf) = (data, data + 12, data + 44, data + 60, data + 96);
        words[name_idx + 1] = (name >> 16) as u16;
        words[name_idx + 2] = name as u16;
        words[arg1_idx + 2] = ((pkt + DP_ARG1) >> 16) as u16;
        words[arg1_idx + 3] = (pkt + DP_ARG1) as u16;
        words[msg_idx + 1] = (msg >> 16) as u16;
        words[msg_idx + 2] = msg as u16;
        words[rport_idx + 1] = (rport >> 16) as u16;
        words[rport_idx + 2] = rport as u16;

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, TRAP_TABLE_END, &words);
        crate::guestmem::write_c_string(&mut mem, name, b"SYS:f.txt");
        // The pre-built StandardPacket, minus the run-time dp_Arg1 the
        // guest code fills in: message.ln_Name -> packet (the packet/
        // message linkage the RKRM documents), dp_Port -> the reply
        // port, whose mp_MsgList the client initializes itself.
        mem.write_u32(msg + crate::execlist::LN_NAME, pkt);
        mem.write_u32(pkt + DP_PORT, rport);
        mem.write_u32(pkt + DP_TYPE, action);
        mem.write_u32(pkt + DP_ARG2, buf);
        mem.write_u32(pkt + DP_ARG3, arg3);
        crate::execlist::init_list_header(&mut mem, rport + crate::execlist::MP_MSGLIST);

        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry: TRAP_TABLE_END,
                load_end: data + 0x100,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        let vfs = Vfs::new(VfsConfig {
            volumes: vec![("SYS".to_string(), dir.path.clone())],
            assigns: vec![],
            auto_assign_root: None,
            cwd: "SYS:".to_string(),
            ..Default::default()
        })
        .expect("build vfs");
        rt.set_vfs(vfs);

        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        (code, rt, pkt, msg, buf)
    }

    #[test]
    fn end_to_end_action_read_packet_via_raw_putmsg() {
        let dir = TempDir::new("pkt-read");
        std::fs::write(dir.path.join("f.txt"), b"packet payload").unwrap();
        let (code, rt, pkt, msg, buf) = run_packet_program(&dir, ACTION_READ, 64);
        let mem = rt.memory();

        assert_eq!(
            code as u32, msg,
            "GetMsg must find the reply already queued -- the whole point \
             of servicing the packet synchronously inside PutMsg"
        );
        assert_eq!(mem.read_u32(pkt + DP_RES1), 14, "dp_Res1 = bytes read");
        assert_eq!(mem.read_u32(pkt + DP_RES2), 0);
        assert_eq!(
            mem.read_u8(msg + crate::execlist::LN_TYPE),
            crate::execlist::NT_REPLYMSG,
            "the replied message must look replied"
        );
        let got: Vec<u8> = (0..14).map(|i| mem.read_u8(buf + i)).collect();
        assert_eq!(got, b"packet payload");
    }

    #[test]
    fn end_to_end_unknown_action_packet_replies_action_not_known() {
        let dir = TempDir::new("pkt-unknown");
        std::fs::write(dir.path.join("f.txt"), b"x").unwrap();
        let (code, rt, pkt, msg, _) = run_packet_program(&dir, 4242, 0);
        let mem = rt.memory();

        assert_eq!(
            code as u32, msg,
            "even an unknown action must be replied, not swallowed -- a \
             client blocked on the reply port would otherwise hang"
        );
        assert_eq!(
            mem.read_u32(pkt + DP_RES1),
            DOSFALSE,
            "0, not -1: -1 is DOSTRUE to a caller of a boolean action"
        );
        assert_eq!(mem.read_u32(pkt + DP_RES2), ERROR_ACTION_NOT_KNOWN as u32);
    }

    // --- issue #196: the path actions ixemul.library sends ---

    /// One argument of a packet [`run_path_packet`] sends.
    enum PktArg {
        /// The lock on `SYS:` the guest takes first.
        Lock,
        /// A BSTR, passed as a `BPTR`.
        Bstr(&'static str),
        /// A C string, passed as an address.
        CStr(&'static str),
        /// These bytes, passed as an address.
        Bytes(Vec<u8>),
        /// These bytes, passed as a `BPTR`.
        BytesBptr(Vec<u8>),
        Raw(u32),
    }

    /// Locks `SYS:` (`dir`), puts that lock into the packet's
    /// [`PktArg::Lock`] arguments and `PutMsg`s the packet to the lock's
    /// `fl_Task` -- what ixemul.library's `__plock()` does with the
    /// `dvp_Lock` and `dvp_Port` `GetDeviceProc` hands it. Returns
    /// `(Res1, Res2, runtime, the address of each argument's data)`.
    fn run_path_packet(
        dir: &TempDir,
        action: u32,
        args: Vec<PktArg>,
    ) -> (u32, u32, Runtime<M68kCpu>, Vec<u32>) {
        run_packet_to(dir, false, action, args)
    }

    /// [`run_path_packet`], sent to `pr_ConsoleTask` if `console`.
    fn run_packet_to(
        dir: &TempDir,
        console: bool,
        action: u32,
        args: Vec<PktArg>,
    ) -> (u32, u32, Runtime<M68kCpu>, Vec<u32>) {
        let mut words = Vec::new();
        let name_idx = words.len();
        push_move_imm_to_d(&mut words, 1, 0); // D1 = &"SYS:" (patched)
        push_move_imm_to_d(&mut words, 2, crate::doslock::SHARED_LOCK as u32);
        push_jsr(&mut words, 6, -84); // Lock(a6) -> D0 = BPTR
        let mut lock_stores = Vec::new();
        for (i, arg) in args.iter().enumerate() {
            if let PktArg::Lock = arg {
                lock_stores.push((words.len(), i));
                words.push(0x23C0); // MOVE.L D0,(xxx).L -- dp_ArgN (patched)
                words.push(0);
                words.push(0);
            }
        }
        words.push(0x2C7C); // MOVEA.L #EXEC_LIBRARY_BASE,A6
        words.push((crate::dispatch::EXEC_LIBRARY_BASE >> 16) as u16);
        words.push(crate::dispatch::EXEC_LIBRARY_BASE as u16);
        if console {
            words.push(0x93C9); // SUBA.L A1,A1
            push_jsr(&mut words, 6, -294); // FindTask(a6)
        } else {
            words.push(0xE580); // ASL.L #2,D0 (BPTR -> address)
        }
        words.push(0x2640); // MOVEA.L D0,A3
        words.push(0x206B); // MOVEA.L (port,A3),A0
        words.push(if console {
            crate::exectask::PR_CONSOLE_TASK_OFFSET as u16
        } else {
            12 // fl_Task
        });
        let msg_idx = words.len();
        words.push(0x227C); // MOVEA.L #MSG,A1 (patched)
        words.push(0);
        words.push(0);
        push_jsr(&mut words, 6, -366); // PutMsg(a6)
        let rport_idx = words.len();
        words.push(0x207C); // MOVEA.L #RPORT,A0 (patched)
        words.push(0);
        words.push(0);
        push_jsr(&mut words, 6, -372); // GetMsg(a6)
        words.push(RTS);

        let data = (TRAP_TABLE_END + (words.len() as u32) * 2 + 3) & !3;
        let (name, pkt, msg, rport) = (data, data + 8, data + 56, data + 80);
        let mut free = data + 120;
        words[name_idx + 1] = (name >> 16) as u16;
        words[name_idx + 2] = name as u16;
        for (idx, i) in &lock_stores {
            let slot = pkt + DP_ARG1 + 4 * *i as u32;
            words[idx + 1] = (slot >> 16) as u16;
            words[idx + 2] = slot as u16;
        }
        words[msg_idx + 1] = (msg >> 16) as u16;
        words[msg_idx + 2] = msg as u16;
        words[rport_idx + 1] = (rport >> 16) as u16;
        words[rport_idx + 2] = rport as u16;

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, TRAP_TABLE_END, &words);
        crate::guestmem::write_c_string(&mut mem, name, b"SYS:");
        mem.write_u32(msg + crate::execlist::LN_NAME, pkt);
        mem.write_u32(pkt + DP_PORT, rport);
        mem.write_u32(pkt + DP_TYPE, action);
        crate::execlist::init_list_header(&mut mem, rport + crate::execlist::MP_MSGLIST);
        let mut addrs = Vec::new();
        for (i, arg) in args.iter().enumerate() {
            let slot = pkt + DP_ARG1 + 4 * i as u32;
            let at = free;
            let (value, bytes): (u32, Vec<u8>) = match arg {
                PktArg::Lock => (0, Vec::new()),
                PktArg::Raw(v) => (*v, Vec::new()),
                PktArg::Bstr(s) => {
                    let mut b = vec![s.len() as u8];
                    b.extend_from_slice(s.as_bytes());
                    (at >> 2, b)
                }
                PktArg::CStr(s) => {
                    let mut b = s.as_bytes().to_vec();
                    b.push(0);
                    (at, b)
                }
                PktArg::Bytes(b) => (at, b.clone()),
                PktArg::BytesBptr(b) => (at >> 2, b.clone()),
            };
            for (j, b) in bytes.iter().enumerate() {
                mem.write_u8(at + j as u32, *b);
            }
            free = (free + bytes.len() as u32 + 3) & !3;
            addrs.push(at);
            if !matches!(arg, PktArg::Lock) {
                mem.write_u32(slot, value);
            }
        }

        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry: TRAP_TABLE_END,
                load_end: free + 0x40,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        let vfs = Vfs::new(VfsConfig {
            volumes: vec![("SYS".to_string(), dir.path.clone())],
            assigns: vec![],
            auto_assign_root: None,
            cwd: "SYS:".to_string(),
            ..Default::default()
        })
        .expect("build vfs");
        rt.set_vfs(vfs);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code as u32, msg, "the packet must be replied");
        let mem = rt.memory();
        let (res1, res2) = (mem.read_u32(pkt + DP_RES1), mem.read_u32(pkt + DP_RES2));
        (res1, res2, rt, addrs)
    }

    #[test]
    fn action_create_dir_creates_the_directory_and_returns_a_lock() {
        let dir = TempDir::new("pkt-createdir");
        let (res1, res2, _, _) = run_path_packet(
            &dir,
            ACTION_CREATE_DIR,
            vec![PktArg::Lock, PktArg::Bstr("newdir")],
        );
        assert_ne!(res1, 0, "Res1 = a lock on the new directory");
        assert_eq!(res2, 0);
        assert!(dir.path.join("newdir").is_dir());
    }

    #[test]
    fn action_delete_object_deletes_and_reports_a_missing_object() {
        let dir = TempDir::new("pkt-delete");
        std::fs::write(dir.path.join("f.txt"), b"x").unwrap();
        let (res1, _, _, _) = run_path_packet(
            &dir,
            ACTION_DELETE_OBJECT,
            vec![PktArg::Lock, PktArg::Bstr("f.txt")],
        );
        assert_eq!(res1, DOSTRUE);
        assert!(!dir.path.join("f.txt").exists());

        let (res1, res2, _, _) = run_path_packet(
            &dir,
            ACTION_DELETE_OBJECT,
            vec![PktArg::Lock, PktArg::Bstr("f.txt")],
        );
        assert_eq!(res1, DOSFALSE);
        assert_eq!(res2, ERROR_OBJECT_NOT_FOUND as u32);
    }

    #[test]
    fn action_rename_object_renames() {
        let dir = TempDir::new("pkt-rename");
        std::fs::write(dir.path.join("a"), b"x").unwrap();
        let (res1, _, _, _) = run_path_packet(
            &dir,
            ACTION_RENAME_OBJECT,
            vec![
                PktArg::Lock,
                PktArg::Bstr("a"),
                PktArg::Lock,
                PktArg::Bstr("b"),
            ],
        );
        assert_eq!(res1, DOSTRUE);
        assert!(!dir.path.join("a").exists());
        assert_eq!(std::fs::read(dir.path.join("b")).unwrap(), b"x");
    }

    #[test]
    fn action_set_protect_write_protects() {
        let dir = TempDir::new("pkt-protect");
        let f = dir.path.join("f.txt");
        std::fs::write(&f, b"x").unwrap();
        const FIBF_WRITE: u32 = 1 << 2;
        let (res1, _, _, _) = run_path_packet(
            &dir,
            ACTION_SET_PROTECT,
            vec![
                PktArg::Raw(0),
                PktArg::Lock,
                PktArg::Bstr("f.txt"),
                PktArg::Raw(FIBF_WRITE),
            ],
        );
        assert_eq!(res1, DOSTRUE);
        let readonly = std::fs::metadata(&f).unwrap().permissions().readonly();
        let mut perms = std::fs::metadata(&f).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        std::fs::set_permissions(&f, perms).unwrap();
        assert!(readonly);
    }

    #[test]
    fn action_set_date_records_the_datestamp() {
        let dir = TempDir::new("pkt-setdate");
        std::fs::write(dir.path.join("f.txt"), b"x").unwrap();
        let mut ds = Vec::new();
        for v in [8000u32, 600, 25] {
            ds.extend_from_slice(&v.to_be_bytes());
        }
        let (res1, _, _, _) = run_path_packet(
            &dir,
            ACTION_SET_DATE,
            vec![
                PktArg::Raw(0),
                PktArg::Lock,
                PktArg::Bstr("f.txt"),
                PktArg::Bytes(ds),
            ],
        );
        assert_eq!(res1, DOSTRUE);
        let meta = crate::dosmeta::read_sidecar(&dir.path.join("f.txt")).unwrap();
        assert_eq!(meta.date, (8000, 600, 25));
    }

    #[test]
    fn action_set_owner_succeeds_only_for_an_existing_object() {
        let dir = TempDir::new("pkt-setowner");
        std::fs::write(dir.path.join("f.txt"), b"x").unwrap();
        let (res1, _, _, _) = run_path_packet(
            &dir,
            ACTION_SET_OWNER,
            vec![
                PktArg::Raw(0),
                PktArg::Lock,
                PktArg::Bstr("f.txt"),
                PktArg::Raw(0x0001_0002),
            ],
        );
        assert_eq!(res1, DOSTRUE);
        let (res1, res2, _, _) = run_path_packet(
            &dir,
            ACTION_SET_OWNER,
            vec![
                PktArg::Raw(0),
                PktArg::Lock,
                PktArg::Bstr("missing"),
                PktArg::Raw(0),
            ],
        );
        assert_eq!(res1, DOSFALSE);
        assert_eq!(res2, ERROR_OBJECT_NOT_FOUND as u32);
    }

    #[test]
    fn action_make_link_soft_creates_a_link() {
        let dir = TempDir::new("pkt-makelink");
        std::fs::write(dir.path.join("f.txt"), b"x").unwrap();
        let (res1, res2, _, _) = run_path_packet(
            &dir,
            ACTION_MAKE_LINK,
            vec![
                PktArg::Lock,
                PktArg::Bstr("ln"),
                PktArg::CStr("f.txt"),
                PktArg::Raw(LINK_SOFT),
            ],
        );
        assert_eq!((res1, res2), (DOSTRUE, 0));
        assert!(std::fs::symlink_metadata(dir.path.join("ln")).is_ok());
    }

    #[test]
    fn action_disk_info_fills_the_infodata() {
        let dir = TempDir::new("pkt-diskinfo");
        let (res1, _, rt, addrs) =
            run_path_packet(&dir, ACTION_DISK_INFO, vec![PktArg::BytesBptr(vec![0; 36])]);
        assert_eq!(res1, DOSTRUE);
        let info = addrs[0];
        assert_eq!(
            rt.memory().read_u32(info + ID_BYTESPERBLOCK_OFFSET),
            BYTES_PER_BLOCK
        );
        assert_eq!(rt.memory().read_u32(info + ID_DISKTYPE_OFFSET), ID_DOS_DISK);
    }

    #[test]
    fn action_disk_info_putmsg_to_the_console_describes_the_console() {
        let dir = TempDir::new("pkt-coninfo");
        let args = vec![PktArg::BytesBptr(vec![0xAA; INFODATA_SIZE as usize])];
        let (res1, res2, rt, addrs) = run_packet_to(&dir, true, ACTION_DISK_INFO, args);
        assert_eq!((res1, res2), (DOSTRUE, 0));
        let mem = rt.memory();
        assert_eq!(mem.read_u32(addrs[0] + ID_DISKTYPE_OFFSET), ID_CON_CONSOLE);
        assert_eq!(mem.read_u32(addrs[0] + ID_VOLUMENODE_OFFSET), 0);
    }

    /// Real Kickstart 3.1's console knows neither.
    #[test]
    fn the_console_refuses_action_info_and_undisk_info() {
        const ACTION_UNDISK_INFO: u32 = 513;
        let dir = TempDir::new("pkt-conundisk");
        for action in [ACTION_INFO, ACTION_UNDISK_INFO] {
            let args = vec![PktArg::Raw(0), PktArg::Raw(0)];
            let (res1, res2, _, _) = run_packet_to(&dir, true, action, args);
            assert_eq!(
                (res1, res2),
                (DOSFALSE, ERROR_ACTION_NOT_KNOWN as u32),
                "{action}"
            );
        }
    }

    #[test]
    fn a_raw_console_reports_raw() {
        let mut mem = FlatMemory::new(0x100);
        fill_console_info(&mut mem, 0x40, true);
        assert_eq!(mem.read_u32(0x40 + ID_DISKTYPE_OFFSET), ID_RAW_CONSOLE);
    }

    /// LhA 2.15 takes `id_VolumeNode` for the console's `Window` and
    /// divides by its font height: it must not be a volume's node.
    #[test]
    fn action_disk_info_to_the_console_task_describes_the_console() {
        let mut words = vec![0x2C7C]; // MOVEA.L #EXEC_LIBRARY_BASE,A6
        words.push((crate::dispatch::EXEC_LIBRARY_BASE >> 16) as u16);
        words.push(crate::dispatch::EXEC_LIBRARY_BASE as u16);
        words.push(0x93C9); // SUBA.L A1,A1
        push_jsr(&mut words, 6, -294); // FindTask(a6)
        words.push(0x2040); // MOVEA.L D0,A0
        words.push(0x2228); // MOVE.L (pr_ConsoleTask,A0),D1
        words.push(crate::exectask::PR_CONSOLE_TASK_OFFSET as u16);
        words.push(0x2C7C); // MOVEA.L #DOS_LIBRARY_BASE,A6
        words.push((DOS_LIBRARY_BASE >> 16) as u16);
        words.push(DOS_LIBRARY_BASE as u16);
        push_move_imm_to_d(&mut words, 2, ACTION_DISK_INFO);
        let info_idx = words.len();
        push_move_imm_to_d(&mut words, 3, 0); // D3 = InfoData BPTR (patched)
        push_jsr(&mut words, 6, -240); // DoPkt(a6)
        words.push(RTS);

        let info = (TRAP_TABLE_END + (words.len() as u32) * 2 + 3) & !3;
        let bptr = bptr_from_addr(info);
        words[info_idx + 1] = (bptr >> 16) as u16;
        words[info_idx + 2] = bptr as u16;
        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, TRAP_TABLE_END, &words);
        for offset in (0..INFODATA_SIZE).step_by(4) {
            mem.write_u32(info + offset, 0xAAAA_AAAA);
        }
        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry: TRAP_TABLE_END,
                load_end: info + 64,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        // A current directory on a volume, whose node was the wrong answer.
        let vfs = Vfs::new(VfsConfig {
            volumes: vec![("SYS".to_string(), PathBuf::from("/tmp"))],
            cwd: "SYS:".to_string(),
            ..Default::default()
        })
        .expect("build vfs");
        rt.set_vfs(vfs);
        let code = rt.run(&mut Vec::new(), None).expect("run should succeed");
        assert_eq!(code, DOSTRUE as i32);
        for offset in (0..INFODATA_SIZE).step_by(4) {
            let expected = if offset == ID_DISKTYPE_OFFSET {
                ID_CON_CONSOLE
            } else {
                0
            };
            assert_eq!(rt.memory().read_u32(info + offset), expected, "{offset}");
        }
    }

    #[test]
    fn info_fills_the_infodata_and_returns_dostrue() {
        let mut words = Vec::new();
        push_move_imm_to_d(&mut words, 1, 0); // D1 = lock (0: current dir)
        let buf_idx = words.len();
        push_move_imm_to_d(&mut words, 2, 0); // D2 = &InfoData (patched)
        push_jsr(&mut words, 6, -114); // Info(a6)
        words.push(RTS);
        let buf = (TRAP_TABLE_END + (words.len() as u32) * 2 + 3) & !3;
        words[buf_idx + 1] = (buf >> 16) as u16;
        words[buf_idx + 2] = buf as u16;
        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, TRAP_TABLE_END, &words);
        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry: TRAP_TABLE_END,
                load_end: buf + 0x40,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code as u32, DOSTRUE);
        assert_eq!(
            rt.memory().read_u32(buf + ID_BYTESPERBLOCK_OFFSET),
            BYTES_PER_BLOCK
        );
    }

    #[test]
    fn scale_capacity_reports_512_byte_blocks_with_used_derived_from_available() {
        // 1 MiB total, 256 KiB available: 2048 blocks, 1536 used.
        assert_eq!(scale_capacity(1 << 20, 1 << 18), (2048, 1536, 512));
        // Available can't exceed total.
        assert_eq!(scale_capacity(4096, 1 << 30), (8, 0, 512));
    }

    #[test]
    fn scale_capacity_doubles_the_block_size_until_the_count_fits_a_signed_long() {
        // 4 TiB / 512 = 2^33 blocks: overflows; 4 TiB / 4096 = 2^30 fits.
        let (blocks, used, bpb) = scale_capacity(4 << 40, 1 << 40);
        assert_eq!(bpb, 4096);
        assert_eq!(blocks, 1 << 30);
        assert_eq!(used, 3 << 28);
        assert!(blocks <= i32::MAX as u32);
    }

    #[cfg(unix)]
    #[test]
    fn host_space_reports_a_nonempty_filesystem_and_none_for_a_missing_path() {
        let dir = TempDir::new("pkt-hostspace");
        let (total, avail) = host_space(&dir.path).expect("a real directory has a filesystem");
        assert!(total > 0 && avail <= total);
        assert_eq!(host_space(&dir.path.join("does-not-exist")), None);
    }

    #[cfg(unix)]
    #[test]
    fn action_disk_info_reports_the_host_filesystem_not_the_fixed_placeholder() {
        let dir = TempDir::new("pkt-diskinfo-real");
        let (_, _, rt, addrs) =
            run_path_packet(&dir, ACTION_DISK_INFO, vec![PktArg::BytesBptr(vec![0; 36])]);
        let (total, avail) = host_space(&dir.path).unwrap();
        let (blocks, _, bpb) = scale_capacity(total, avail);
        let m = rt.memory();
        assert_eq!(m.read_u32(addrs[0] + ID_NUMBLOCKS_OFFSET), blocks);
        assert_eq!(m.read_u32(addrs[0] + ID_BYTESPERBLOCK_OFFSET), bpb);
        // Free space can move between the two statvfs calls; the used
        // count only has to be a sane fraction of the total.
        assert!(m.read_u32(addrs[0] + ID_NUMBLOCKSUSED_OFFSET) <= blocks);
    }

    #[test]
    fn action_wait_char_reports_no_character() {
        let dir = TempDir::new("pkt-waitchar");
        let (res1, res2, _, _) =
            run_path_packet(&dir, ACTION_WAIT_CHAR, vec![PktArg::Raw(1_000_000)]);
        assert_eq!((res1, res2), (DOSFALSE, 0));
    }

    #[test]
    fn screen_mode_packet_is_an_action_not_known_without_a_terminal_315() {
        // With stdin a terminal the packet switches it (see hostterm), so
        // this only means something under a pipe, as CI runs it; a
        // developer's own terminal must not be switched by a test.
        if crate::hostterm::stdin_is_tty() {
            return;
        }
        let dir = TempDir::new("pkt-screenmode");
        let (res1, res2, _, _) = run_path_packet(&dir, ACTION_SCREEN_MODE, vec![PktArg::Raw(1)]);
        assert_eq!((res1, res2), (DOSFALSE, ERROR_ACTION_NOT_KNOWN as u32));
    }

    // --- issue #186: AllocDosObject(DOS_FILEHANDLE) + packet-level
    // ACTION_LOCATE_OBJECT/ACTION_FINDOUTPUT, reproducing the real
    // ixemul.library call sequence as closely as this test harness can
    // manage at the m68k-instruction level. ---

    /// `AllocDosObject(DOS_FILEHANDLE, NULL)` then immediately
    /// `FreeDosObject(DOS_FILEHANDLE, obj)` -- the simplest possible
    /// proof that both new `type` cases reach real trap dispatch
    /// cleanly (no `DispatchError`, i.e. neither side hits the
    /// "unimplemented type" guard nor a bogus heap-free). The fuller
    /// open/lock/packet dance below is a separate test so a failure
    /// here points straight at `alloc_dos_object_handler`/
    /// `free_dos_object_handler` rather than anywhere else.
    #[test]
    fn end_to_end_alloc_and_free_dos_filehandle_roundtrip() {
        const DOS_FILEHANDLE: u32 = 0;
        let mut words = Vec::new();
        push_move_imm_to_d(&mut words, 1, DOS_FILEHANDLE);
        push_move_imm_to_d(&mut words, 2, 0); // tags = NULL
        push_jsr(&mut words, 6, -228); // AllocDosObject(a6) -> D0 = addr
        words.push(move_reg_to_reg(2, 0)); // D2 = addr (FreeDosObject's object arg)
        push_move_imm_to_d(&mut words, 1, DOS_FILEHANDLE);
        push_jsr(&mut words, 6, -234); // FreeDosObject(a6)
        words.push(RTS);

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, TRAP_TABLE_END, &words);
        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry: TRAP_TABLE_END,
                load_end: TRAP_TABLE_END + (words.len() as u32) * 2 + 0x100,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        let mut out = Vec::new();
        rt.run(&mut out, None)
            .expect("AllocDosObject(DOS_FILEHANDLE) then FreeDosObject should not error");
    }

    /// The full real-world sequence issue #186 is about:
    /// `AllocDosObject(DOS_FILEHANDLE)` to get a `FileHandle` of its
    /// own, `Lock("SYS:")` to get a directory lock, a raw
    /// `ACTION_LOCATE_OBJECT` packet sent to that lock's `fl_Task` to
    /// resolve a subdirectory by name (exactly `ixemul.library`'s
    /// `__plock()`), then a raw `ACTION_FINDOUTPUT` packet -- using the
    /// `AllocDosObject`'d `FileHandle` and the lock `ACTION_LOCATE_OBJECT`
    /// just returned -- to create a new file in that subdirectory
    /// (exactly `ixemul.library`'s `__open()`). Both packets are sent
    /// to the same port (the `FileHandle`'s own `fh_Type`, read back out
    /// of guest memory -- it's the same synthetic port a lock's
    /// `fl_Task` carries, see `doslock.rs`'s module docs). Routing,
    /// `ACTION_WRITE`/`ACTION_READ`/`ACTION_END`, and the matching
    /// `FreeDosObject` close-out are already covered by
    /// `end_to_end_action_read_packet_via_raw_putmsg` (above, via the
    /// ordinary `Open()`-sourced handle) and
    /// `crate::dosfile`'s/`crate::doslock`'s own direct `DosState` unit
    /// tests -- this test's job is specifically the new `AllocDosObject(
    /// DOS_FILEHANDLE)` + `ACTION_LOCATE_OBJECT` + `ACTION_FINDOUTPUT`
    /// wiring, proven through real trap dispatch rather than by calling
    /// `DosState` methods directly.
    #[test]
    fn end_to_end_allocdosobject_locate_object_and_findoutput_via_raw_putmsg() {
        let dir = TempDir::new("pkt-filehandle");
        std::fs::create_dir(dir.path.join("sub")).unwrap();

        let mut words = Vec::new();

        // AllocDosObject(DOS_FILEHANDLE, NULL) -> D0 = fh addr.
        push_move_imm_to_d(&mut words, 1, 0); // DOS_FILEHANDLE
        push_move_imm_to_d(&mut words, 2, 0); // tags = NULL
        push_jsr(&mut words, 6, -228); // AllocDosObject(a6)
        words.push(move_reg_to_reg(3, 0)); // D3 = fh addr (kept for later)
        words.push(lsr_l_2_d(0)); // D0 = fh BPTR
        let pkt2_arg1_patch = words.len();
        words.push(move_d_to_abs(0)); // MOVE.L D0,(pkt2+DP_ARG1).L
        push_word_pair(&mut words, 0); // patched below

        // Read fh_Type (offset 8) off the FileHandle we just got, so
        // both packets below know which port to PutMsg to.
        words.push(movea_reg(3, 3)); // A3 = fh addr
        words.push(move_disp_to_d(4, 3)); // D4 = (FH_TYPE_OFFSET,A3)
        words.push(crate::dosfile::FH_TYPE_OFFSET as u16);

        // Lock("SYS:", SHARED_LOCK) -> D0 = lock1 BPTR.
        let sysname_idx = words.len();
        push_move_imm_to_d(&mut words, 1, 0); // D1 = &"SYS:" (patched)
        push_move_imm_to_d(&mut words, 2, crate::doslock::SHARED_LOCK as u32);
        push_jsr(&mut words, 6, -84); // Lock(a6)
        let pkt1_arg1_patch = words.len();
        words.push(move_d_to_abs(0)); // MOVE.L D0,(pkt1+DP_ARG1).L
        push_word_pair(&mut words, 0); // patched below

        // Switch to exec.library for PutMsg/GetMsg.
        words.push(movea_imm(6)); // A6 = #EXEC_LIBRARY_BASE (patched)
        push_word_pair(&mut words, crate::dispatch::EXEC_LIBRARY_BASE);

        // PutMsg(pkt1's message) to fh_Type, then GetMsg the reply.
        words.push(movea_reg(0, 4)); // A0 = D4 (port)
        let msg1_idx = words.len();
        words.push(movea_imm(1)); // A1 = &msg1 (patched)
        push_word_pair(&mut words, 0);
        push_jsr(&mut words, 6, -366); // PutMsg(a6)
        let rport1_idx = words.len();
        words.push(movea_imm(0)); // A0 = &rport (patched)
        push_word_pair(&mut words, 0);
        push_jsr(&mut words, 6, -372); // GetMsg(a6)

        // Read pkt1's dp_Res1 (the ACTION_LOCATE_OBJECT result lock) and
        // store it into pkt2's dp_Arg2 (FINDOUTPUT's parent lock).
        let pkt1_res1_idx = words.len();
        words.push(move_abs_to_d(0)); // D0 = (pkt1+DP_RES1)
        push_word_pair(&mut words, 0);
        let pkt2_arg2_patch = words.len();
        words.push(move_d_to_abs(0)); // (pkt2+DP_ARG2) = D0
        push_word_pair(&mut words, 0);

        // PutMsg(pkt2's message) to fh_Type, then GetMsg the reply.
        words.push(movea_reg(0, 4)); // A0 = D4 (port)
        let msg2_idx = words.len();
        words.push(movea_imm(1)); // A1 = &msg2 (patched)
        push_word_pair(&mut words, 0);
        push_jsr(&mut words, 6, -366); // PutMsg(a6)
        let rport2_idx = words.len();
        words.push(movea_imm(0)); // A0 = &rport (patched)
        push_word_pair(&mut words, 0);
        push_jsr(&mut words, 6, -372); // GetMsg(a6)
        words.push(RTS);

        // --- Layout the data region right after the code, 4-byte
        // aligned throughout (every BSTR/packet/message/port address
        // below is passed as a BPTR somewhere, which requires it). ---
        let base = (TRAP_TABLE_END + (words.len() as u32) * 2 + 3) & !3;
        let sysname_addr = base;
        let subname_addr = sysname_addr + 8; // C string "SYS:\0", padded
        let pkt1 = subname_addr + 8; // BSTR len=3 "sub", padded
        let msg1 = pkt1 + 36;
        let pkt2 = msg1 + 16;
        let msg2 = pkt2 + 36;
        let rport = msg2 + 16;
        let filename_addr = rport + 36; // BSTR len=7 "new.txt"

        words[sysname_idx + 1] = (sysname_addr >> 16) as u16;
        words[sysname_idx + 2] = sysname_addr as u16;
        words[pkt2_arg1_patch + 1] = ((pkt2 + DP_ARG1) >> 16) as u16;
        words[pkt2_arg1_patch + 2] = (pkt2 + DP_ARG1) as u16;
        words[pkt1_arg1_patch + 1] = ((pkt1 + DP_ARG1) >> 16) as u16;
        words[pkt1_arg1_patch + 2] = (pkt1 + DP_ARG1) as u16;
        words[msg1_idx + 1] = (msg1 >> 16) as u16;
        words[msg1_idx + 2] = msg1 as u16;
        words[rport1_idx + 1] = (rport >> 16) as u16;
        words[rport1_idx + 2] = rport as u16;
        words[pkt1_res1_idx + 1] = ((pkt1 + DP_RES1) >> 16) as u16;
        words[pkt1_res1_idx + 2] = (pkt1 + DP_RES1) as u16;
        words[pkt2_arg2_patch + 1] = ((pkt2 + DP_ARG2) >> 16) as u16;
        words[pkt2_arg2_patch + 2] = (pkt2 + DP_ARG2) as u16;
        words[msg2_idx + 1] = (msg2 >> 16) as u16;
        words[msg2_idx + 2] = msg2 as u16;
        words[rport2_idx + 1] = (rport >> 16) as u16;
        words[rport2_idx + 2] = rport as u16;

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, TRAP_TABLE_END, &words);
        crate::guestmem::write_c_string(&mut mem, sysname_addr, b"SYS:");
        crate::guestmem::write_bstr(&mut mem, subname_addr, b"sub");
        crate::guestmem::write_bstr(&mut mem, filename_addr, b"new.txt");

        mem.write_u32(pkt1 + DP_PORT, rport);
        mem.write_u32(pkt1 + DP_TYPE, ACTION_LOCATE_OBJECT);
        mem.write_u32(
            pkt1 + DP_ARG2,
            crate::guestmem::bptr_from_addr(subname_addr),
        );
        mem.write_u32(pkt1 + DP_ARG3, crate::doslock::SHARED_LOCK as u32);
        mem.write_u32(msg1 + crate::execlist::LN_NAME, pkt1);

        mem.write_u32(pkt2 + DP_PORT, rport);
        mem.write_u32(pkt2 + DP_TYPE, ACTION_FINDOUTPUT);
        mem.write_u32(
            pkt2 + DP_ARG3,
            crate::guestmem::bptr_from_addr(filename_addr),
        );
        mem.write_u32(msg2 + crate::execlist::LN_NAME, pkt2);

        crate::execlist::init_list_header(&mut mem, rport + crate::execlist::MP_MSGLIST);

        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry: TRAP_TABLE_END,
                load_end: filename_addr + 16,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        let vfs = Vfs::new(VfsConfig {
            volumes: vec![("SYS".to_string(), dir.path.clone())],
            assigns: vec![],
            auto_assign_root: None,
            cwd: "SYS:".to_string(),
            ..Default::default()
        })
        .expect("build vfs");
        rt.set_vfs(vfs);

        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        let mem = rt.memory();

        assert_eq!(
            code as u32, msg2,
            "GetMsg must find packet 2's reply already queued"
        );
        assert_ne!(
            mem.read_u32(pkt1 + DP_RES1),
            0,
            "ACTION_LOCATE_OBJECT should produce a real lock on SYS:sub"
        );
        assert_eq!(mem.read_u32(pkt1 + DP_RES2), 0);
        assert_eq!(
            mem.read_u32(pkt2 + DP_RES1),
            DOSTRUE,
            "ACTION_FINDOUTPUT should succeed"
        );
        assert_eq!(mem.read_u32(pkt2 + DP_RES2), 0);
        assert!(
            dir.path.join("sub").join("new.txt").is_file(),
            "ACTION_FINDOUTPUT should have created SYS:sub/new.txt on the host"
        );
    }
}
