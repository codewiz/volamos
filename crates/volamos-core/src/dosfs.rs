//! `dos.library` `IsFileSystem`: whether the handler responsible for a
//! path is a file system (i.e. backs named files/directories on a
//! volume), as opposed to a device-style handler like `CON:`/`PIPE:`
//! that this runtime doesn't model at all.
//!
//! Found missing while running the real Workbench 3.1.4 `C:/List`
//! binary: it checks this before scanning its target path.
//!
//! # Scope
//!
//! This runtime only ever backs paths with either a host-directory
//! [`crate::vfs::Vfs`] volume/assign (always a real file system) or the
//! host stdin/stdout streams (never a file system, and never named by a
//! device string a guest could pass here in the first place -- see
//! [`crate::dosfile`]'s module docs). So the real question collapses to:
//! does `name`'s device/volume prefix (or, if it has none, the current
//! directory's) resolve through the `Vfs` at all? Only that prefix is
//! looked at: `IsFileSystem`'s contract is a "name of device in question",
//! and `List` passes a whole pattern, whose directory part need not name
//! anything that exists (`DH0:#?/f#?` -- issue #76). The device's own
//! directory has to exist: with `--auto-assign` any name resolves to one,
//! `CON:` included.
//!
//! The one documented special case kept explicitly: `"*"` (the calling
//! process's own console) is never a file system, per the RKRM's own
//! `IsFileSystem34` workaround listing.

use crate::cpu::{Cpu, DataRegister};
use crate::dispatch::{DOS_LIBRARY_BASE, DispatchError, HandlerContext, LibraryTable};
use crate::guestmem::read_c_string;
use crate::lvos::dos::DOS_LVOS;
use crate::vfs::ResolveMode;

const DOSTRUE: u32 = 0xFFFF_FFFF;
const DOSFALSE: u32 = 0;

/// `IsFileSystem` (`D1` = path). `D0` = `DOSTRUE`/`DOSFALSE`. Cannot
/// fail (no `IoErr()` is set either way, per the RKRM).
fn is_file_system_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let path_addr = ctx.cpu.data_register(DataRegister(1));
    let path = read_c_string(ctx.mem, path_addr);

    let result = if path == b"*" {
        false
    } else {
        match &ctx.dos.vfs {
            Some(vfs) => {
                let name = crate::guestmem::guest_name(&path);
                // `:` is the volume of the current directory.
                let device = name.find(':').map_or(":", |i| &name[..=i]);
                // A volume mounted from a disk image is a file system too,
                // though it has no host path for the Vfs to resolve.
                ctx.dos.names_device_volume(&name)
                    || vfs
                        .resolve(device, ResolveMode::MustExist)
                        .is_ok_and(|p| p.exists())
            }
            None => false,
        }
    };

    ctx.cpu
        .set_data_register(DataRegister(0), if result { DOSTRUE } else { DOSFALSE });
    Ok(())
}

/// Registers `IsFileSystem` onto [`DOS_LIBRARY_BASE`], looked up by name
/// through [`DOS_LVOS`]. Called from [`crate::dispatch::Runtime::new`]
/// alongside the other `dos.library` registrations.
pub fn register_dosfs_handlers<C: Cpu + 'static>(table: &mut LibraryTable<C>, mem: &mut C::Memory) {
    table
        .register_by_name(
            mem,
            DOS_LIBRARY_BASE,
            DOS_LVOS,
            "dos.library",
            "IsFileSystem",
            is_file_system_handler::<C>,
        )
        .unwrap_or_else(|e| panic!("IsFileSystem should be in DOS_LVOS: {e}"));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{M68kCpu, TRAP_TABLE_END};
    use crate::dispatch::{Runtime, StartConfig};
    use crate::guestmem::write_c_string;
    use crate::memory::{AddressSpace, FlatMemory};
    use crate::vfs::{Vfs, VfsConfig};
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let path = std::env::temp_dir().join(format!("volamos-dosfs-test-{tag}-{pid}-{n}"));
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

    fn run_is_file_system(path: &[u8], vfs: Option<Vfs>) -> i32 {
        run_is_file_system_with(path, vfs, |_| {})
    }

    /// [`run_is_file_system`], with `prepare` run on the runtime first.
    fn run_is_file_system_with(
        path: &[u8],
        vfs: Option<Vfs>,
        prepare: impl FnOnce(&mut Runtime<M68kCpu>),
    ) -> i32 {
        let mut words = Vec::new();
        let path_idx = push_move_imm_to_d(&mut words, 1, 0);
        push_jsr(&mut words, 6, -708);
        words.push(RTS);

        let path_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        patch_imm32(&mut words, path_idx, path_addr);

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, TRAP_TABLE_END, &words);
        write_c_string(&mut mem, path_addr, path);

        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry: TRAP_TABLE_END,
                load_end: path_addr + 0x40,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        if let Some(v) = vfs {
            rt.set_vfs(v);
        }
        prepare(&mut rt);

        let mut out = Vec::new();
        rt.run(&mut out, None).expect("run should succeed")
    }

    #[test]
    fn a_volume_mounted_from_a_disk_image_is_a_file_system() {
        let tmp = TempDir::new("dev-isfs");
        let mount = |rt: &mut Runtime<M68kCpu>| {
            let disk = crate::diskimage::MemBlockDevice::from_bytes(
                crate::ffsvol::tests::build_test_volume(),
                false,
            );
            let vol = crate::ffsvol::FfsVolume::open(
                std::rc::Rc::new(std::cell::RefCell::new(disk)),
                false,
                None,
            )
            .unwrap();
            rt.dos
                .mount_device_volume("DH0", std::rc::Rc::new(std::cell::RefCell::new(vol)))
                .unwrap();
        };
        for path in [&b"DH0:"[..], b"dh0:sub/nested.txt"] {
            let code = run_is_file_system_with(path, Some(vfs_over(tmp.path())), mount);
            assert_eq!(code, -1, "{}", String::from_utf8_lossy(path));
        }
        let code = run_is_file_system_with(b"NOPE:", Some(vfs_over(tmp.path())), mount);
        assert_eq!(code, 0, "a name nothing answers to is still not one");
    }

    #[test]
    fn end_to_end_known_volume_is_a_file_system() {
        let tmp = TempDir::new("known");
        let code = run_is_file_system(b"SYS:", Some(vfs_over(tmp.path())));
        assert_eq!(code, DOSTRUE as i32);
    }

    #[test]
    fn only_the_device_part_of_the_name_matters_76() {
        // Real `List DH0:#?/f#?` passes the pattern itself.
        let tmp = TempDir::new("pattern");
        for (path, expected) in [
            (&b"SYS:#?/f#?"[..], DOSTRUE),
            (b"SYS:nothere/x", DOSTRUE),
            (b"#?/f#?", DOSTRUE),
            (b"", DOSTRUE),
            (b"NOPE:#?/f#?", DOSFALSE),
        ] {
            let code = run_is_file_system(path, Some(vfs_over(tmp.path())));
            assert_eq!(code, expected as i32, "{}", String::from_utf8_lossy(path));
        }
    }

    #[test]
    fn a_console_is_not_a_file_system_with_auto_assign_76() {
        let tmp = TempDir::new("auto-assign");
        fs::create_dir(tmp.path().join("work")).unwrap();
        for (path, expected) in [
            (&b"CON:0/0/640/200/Title"[..], DOSFALSE),
            (b"CON:", DOSFALSE),
            (b"work:nothere/x", DOSTRUE),
        ] {
            let vfs = Vfs::new(VfsConfig {
                volumes: vec![("SYS".to_string(), tmp.path().to_path_buf())],
                auto_assign_root: Some(tmp.path().to_path_buf()),
                cwd: "SYS:".to_string(),
                ..Default::default()
            })
            .expect("build vfs");
            let code = run_is_file_system(path, Some(vfs));
            assert_eq!(code, expected as i32, "{}", String::from_utf8_lossy(path));
        }
    }

    #[test]
    fn end_to_end_console_star_is_never_a_file_system() {
        let tmp = TempDir::new("star");
        let code = run_is_file_system(b"*", Some(vfs_over(tmp.path())));
        assert_eq!(code, DOSFALSE as i32);
    }

    #[test]
    fn end_to_end_unknown_volume_without_vfs_is_not_a_file_system() {
        let code = run_is_file_system(b"SYS:", None);
        assert_eq!(code, DOSFALSE as i32);
    }
}
