//! `dos.library` `SetOwner` (V39): sets a file system object's owner.
//!
//! Found missing while running AmiSnap's `RESTORE`, which calls it for
//! every entry it writes.
//!
//! The NDK 3.2 autodoc: the owner is a longword, normally the user id in
//! bits 31-16 and the group id in bits 15-0. The filesystem takes no
//! interest in it beyond returning it from `Examine`/`ExNext`/`ExAll`, and
//! the call sends the file system an `ACTION_SET_OWNER` packet.
//!
//! Measured on Kickstart 3.1 (dos.library 40.3, under Copperline): a new
//! file's owner is 0:0 on FFS and in `RAM:`; FFS stores what `SetOwner`
//! gives it and `Examine` returns it, and `RAM:` answers every `SetOwner`,
//! 0 included, with `DOSFALSE` and `ERROR_ACTION_NOT_KNOWN`.
//!
//! # Where the owner is kept
//!
//! - A volume in a disk image ([`crate::dosdev`]) has a place for it in
//!   every OFS/FFS header block, so it is written there and read back.
//! - A host directory has none. The `.uaem` sidecar ([`crate::dosmeta`])
//!   is a format shared with other emulators and has no owner field, so
//!   the owner always reads as 0:0, Kickstart's own default. `SetOwner`
//!   answers accordingly: setting `0` succeeds, as that is what `Examine`
//!   then reports, and any other owner fails with
//!   `ERROR_ACTION_NOT_KNOWN`, as in `RAM:`. A backup tool is then not told
//!   that an owner was restored when it was dropped.
//!
//! The `ACTION_SET_OWNER` packet sent directly to a host volume is more
//! lenient; see [`crate::dospkt`].

use crate::cpu::{Cpu, DataRegister};
use crate::dispatch::{DOS_LIBRARY_BASE, DispatchError, HandlerContext, LibraryTable};
use crate::dosfile::{DosState, map_io_error, map_vfs_error};
use crate::guestmem::read_c_string;
use crate::lvos::dos::DOS_LVOS;
use crate::vfs::ResolveMode;

const DOSTRUE: u32 = 0xFFFF_FFFF;
const DOSFALSE: u32 = 0;

/// `SetOwner`'s work on `name`; see the module docs for what each kind of
/// volume does with `owner`.
fn set_owner(dos: &DosState, name: &str, owner: u32) -> Result<(), i32> {
    if let Some(done) = dos.dev_set_owner(name, owner) {
        return done;
    }
    let vfs = dos
        .vfs
        .as_ref()
        .ok_or(crate::dosfile::ERROR_OBJECT_NOT_FOUND)?;
    // The same checks in the same order as SetProtection and SetComment, so
    // a missing object or a read-only volume is reported as what it is.
    let host_path = vfs
        .resolve(name, ResolveMode::MustExist)
        .map_err(|e| map_vfs_error(&e))?;
    if vfs.is_volume_root(&host_path) {
        return Err(crate::dosfile::ERROR_OBJECT_WRONG_TYPE);
    }
    dos.check_not_in_use(&host_path)?;
    std::fs::metadata(&host_path).map_err(|e| map_io_error(&e))?;
    vfs.check_writable(&host_path)
        .map_err(|e| map_vfs_error(&e))?;
    if owner == 0 {
        Ok(())
    } else {
        Err(crate::dosfile::ERROR_ACTION_NOT_KNOWN)
    }
}

/// `SetOwner` (`D1` = name `CString*`, `D2` = owner). `D0` =
/// `DOSTRUE`/`DOSFALSE` (+ `IoErr()` set on failure).
fn set_owner_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let name_ptr = ctx.cpu.data_register(DataRegister(1));
    let owner = ctx.cpu.data_register(DataRegister(2));
    let name = crate::guestmem::guest_name(&read_c_string(ctx.mem, name_ptr));

    match set_owner(ctx.dos, &name, owner) {
        Ok(()) => ctx.cpu.set_data_register(DataRegister(0), DOSTRUE),
        Err(code) => {
            ctx.dos.set_io_err(code);
            ctx.cpu.set_data_register(DataRegister(0), DOSFALSE);
        }
    }
    Ok(())
}

/// Registers `SetOwner` onto [`DOS_LIBRARY_BASE`], looked up by name
/// through [`DOS_LVOS`]. Called from [`crate::dispatch::Runtime::new`]
/// alongside the other `dos.library` registrations.
pub fn register_dosowner_handlers<C: Cpu + 'static>(
    table: &mut LibraryTable<C>,
    mem: &mut C::Memory,
) {
    table
        .register_by_name(
            mem,
            DOS_LIBRARY_BASE,
            DOS_LVOS,
            "dos.library",
            "SetOwner",
            set_owner_handler::<C>,
        )
        .unwrap_or_else(|e| panic!("SetOwner should be in DOS_LVOS: {e}"));
}

#[cfg(test)]
mod tests {
    use crate::backend::{M68kCpu, TRAP_TABLE_END};
    use crate::dispatch::{Runtime, StartConfig};
    use crate::dosfile::{ERROR_ACTION_NOT_KNOWN, ERROR_OBJECT_NOT_FOUND, ERROR_OBJECT_WRONG_TYPE};
    use crate::guestmem::write_c_string;
    use crate::memory::{AddressSpace, FlatMemory};
    use crate::vfs::{Vfs, VfsConfig};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDir(PathBuf);

    impl TempDir {
        /// A directory holding `f.txt`.
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let path = std::env::temp_dir().join(format!("volamos-dosowner-test-{tag}-{pid}-{n}"));
            std::fs::create_dir_all(&path).expect("create temp dir");
            std::fs::write(path.join("f.txt"), b"x").expect("write f.txt");
            TempDir(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Runs a guest that calls `SetOwner(name, owner)` and, where that
    /// fails, `IoErr()`: `-1` for success, else the error code.
    fn run_set_owner(name: &str, owner: u32, root: &Path) -> i32 {
        const NAME: u32 = TRAP_TABLE_END + 0x100;
        let words = [
            0x223C, // move.l #NAME,d1
            (NAME >> 16) as u16,
            NAME as u16,
            0x243C, // move.l #owner,d2
            (owner >> 16) as u16,
            owner as u16,
            0x4EAE, // jsr SetOwner(a6)
            (-996i16) as u16,
            0x4A80, // tst.l d0
            0x6604, // bne.s done
            0x4EAE, // jsr IoErr(a6)
            (-132i16) as u16,
            0x4E75, // done: rts
        ];
        let mut mem = FlatMemory::new(0x2_0000);
        for (i, w) in words.iter().enumerate() {
            mem.write_u16(TRAP_TABLE_END + 2 * i as u32, *w);
        }
        write_c_string(&mut mem, NAME, name.as_bytes());
        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry: TRAP_TABLE_END,
                load_end: NAME + 0x100,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        rt.set_vfs(
            Vfs::new(VfsConfig {
                volumes: vec![("SYS".to_string(), root.to_path_buf())],
                cwd: "SYS:".to_string(),
                ..Default::default()
            })
            .expect("build vfs"),
        );
        rt.run(&mut Vec::new(), None).expect("run should succeed")
    }

    #[test]
    fn a_host_file_refuses_an_owner_it_cannot_keep() {
        let tmp = TempDir::new("refuse");
        assert_eq!(
            run_set_owner("SYS:f.txt", 0x0001_0002, &tmp.0),
            ERROR_ACTION_NOT_KNOWN
        );
        assert!(
            crate::dosmeta::read_sidecar(&tmp.0.join("f.txt")).is_none(),
            "a refused call writes no sidecar"
        );
    }

    #[test]
    fn owner_zero_is_what_a_host_file_already_has() {
        let tmp = TempDir::new("zero");
        assert_eq!(run_set_owner("SYS:f.txt", 0, &tmp.0), -1);
        assert!(crate::dosmeta::read_sidecar(&tmp.0.join("f.txt")).is_none());
    }

    #[test]
    fn a_missing_object_and_a_volume_root_are_refused_as_such() {
        let tmp = TempDir::new("missing");
        assert_eq!(run_set_owner("SYS:nope", 0, &tmp.0), ERROR_OBJECT_NOT_FOUND);
        assert_eq!(run_set_owner("SYS:", 0, &tmp.0), ERROR_OBJECT_WRONG_TYPE);
    }
}
