//! `dos.library` `Inhibit`, `Format` and `Relabel`: the calls that act on a
//! whole volume rather than a file in it (issue #461).
//!
//! # Scope
//!
//! Only a volume mounted from a disk image ([`crate::dosdev`]) has anything
//! to inhibit, initialise or rename: its filesystem is a real `amiga-ffs`
//! volume, and the service behind it takes `ACTION_INHIBIT`,
//! `ACTION_FORMAT` and `ACTION_RENAME_DISK`. A host-directory volume is not
//! a disk. For one of those the call fails with `ERROR_ACTION_NOT_KNOWN`
//! (209), what a handler answers to a packet it does not implement (NDK
//! `dos.doc`: `Inhibit` "sends an `ACTION_INHIBIT` packet to the indicated
//! handler"), and a name no volume answers to fails with
//! `ERROR_DEVICE_NOT_MOUNTED` (218). Before this, the three LVOs had no
//! handler at all.
//!
//! # The calls (NDK 3.2 `dos.doc`)
//!
//! - `Inhibit(filesystem, flag)`: `DOSTRUE` stops all activity on the volume
//!   until it is called again with `FALSE`; the disk may have changed by then,
//!   so un-inhibiting remounts it. The name has the colon.
//! - `Format(filesystem, volumename, dostype)`: writes an empty filesystem.
//!   "The filesystem should be inhibited before calling Format() to make sure
//!   you don't get an `ERROR_OBJECT_IN_USE`": here, not being inhibited is
//!   that error. `volumename` has no colon. `dostype` is `DOS\0`-`DOS\7`
//!   (OFS/FFS, with international, directory-cache and long-name variants);
//!   another is `ERROR_NOT_A_DOS_DISK`. Only a quick format: the blocks are
//!   not cleared.
//! - `Relabel(volumename, newname)`: renames the volume, in its root block.
//!
//! The mount name (`DH0:`) is the device's, and stays what the guest reaches
//! the volume by; the label written here is the name the disk carries.

use crate::cpu::{Cpu, DataRegister};
use crate::dispatch::{DOS_LIBRARY_BASE, DispatchError, HandlerContext, LibraryTable};
use crate::dosfile::{DosState, ERROR_ACTION_NOT_KNOWN};
use crate::guestmem::{guest_name, read_c_string};
use crate::lvos::dos::DOS_LVOS;

const DOSTRUE: u32 = 0xFFFF_FFFF;
const DOSFALSE: u32 = 0;
/// `ERROR_DEVICE_NOT_MOUNTED`, NDK `dos/dos.h`.
const ERROR_DEVICE_NOT_MOUNTED: i32 = 218;

/// What a whole-volume call came to: the device volume's own answer, or, for
/// a name that isn't one, the error a handler that doesn't take the packet
/// gives (a host volume) or `ERROR_DEVICE_NOT_MOUNTED` (nothing by that name).
fn outcome(dos: &DosState, name: &str, device: Option<Result<(), i32>>) -> Result<(), i32> {
    if let Some(result) = device {
        return result;
    }
    let volume = name.split_once(':').map_or(name, |(volume, _)| volume);
    let host = dos.vfs.as_ref().is_some_and(|vfs| vfs.claims_name(volume));
    Err(if host {
        ERROR_ACTION_NOT_KNOWN
    } else {
        ERROR_DEVICE_NOT_MOUNTED
    })
}

fn finish<C: Cpu>(ctx: &mut HandlerContext<'_, C>, result: Result<(), i32>) {
    match result {
        Ok(()) => ctx.cpu.set_data_register(DataRegister(0), DOSTRUE),
        Err(code) => {
            ctx.dos.set_io_err(code);
            ctx.cpu.set_data_register(DataRegister(0), DOSFALSE);
        }
    }
}

/// `Inhibit` (`D1` = filesystem name with the colon, `D2` = flag). `D0` =
/// `DOSTRUE`/`DOSFALSE` (+ `IoErr()` on failure).
fn inhibit_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let name = guest_name(&read_c_string(
        ctx.mem,
        ctx.cpu.data_register(DataRegister(1)),
    ));
    let on = ctx.cpu.data_register(DataRegister(2)) != 0;
    let result = outcome(ctx.dos, &name, ctx.dos.dev_inhibit(&name, on));
    // The label may have changed: it is a name the volume answers to.
    ctx.dos.dev_sync_vfs();
    finish(ctx, result);
    Ok(())
}

/// `Format` (`D1` = filesystem name with the colon, `D2` = volume name,
/// `D3` = dostype). `D0` = `DOSTRUE`/`DOSFALSE`.
fn format_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let name = guest_name(&read_c_string(
        ctx.mem,
        ctx.cpu.data_register(DataRegister(1)),
    ));
    let label = guest_name(&read_c_string(
        ctx.mem,
        ctx.cpu.data_register(DataRegister(2)),
    ));
    let dostype = ctx.cpu.data_register(DataRegister(3));
    let result = outcome(ctx.dos, &name, ctx.dos.dev_format(&name, &label, dostype));
    // The label may have changed: it is a name the volume answers to.
    ctx.dos.dev_sync_vfs();
    finish(ctx, result);
    Ok(())
}

/// `Relabel` (`D1` = volume name with the colon, `D2` = new name). `D0` =
/// `DOSTRUE`/`DOSFALSE`.
fn relabel_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let name = guest_name(&read_c_string(
        ctx.mem,
        ctx.cpu.data_register(DataRegister(1)),
    ));
    let new = guest_name(&read_c_string(
        ctx.mem,
        ctx.cpu.data_register(DataRegister(2)),
    ));
    let result = outcome(ctx.dos, &name, ctx.dos.dev_relabel(&name, &new));
    // The label may have changed: it is a name the volume answers to.
    ctx.dos.dev_sync_vfs();
    finish(ctx, result);
    Ok(())
}

/// Registers `Inhibit`, `Format` and `Relabel` onto [`DOS_LIBRARY_BASE`],
/// looked up by name through [`DOS_LVOS`]. Called from
/// [`crate::dispatch::Runtime::new`] with the other `dos.library` handlers.
pub fn register_dosvolctl_handlers<C: Cpu + 'static>(
    table: &mut LibraryTable<C>,
    mem: &mut C::Memory,
) {
    type Handler<C> = fn(&mut HandlerContext<'_, C>) -> Result<(), DispatchError>;
    let handlers: [(&str, Handler<C>); 3] = [
        ("Inhibit", inhibit_handler::<C>),
        ("Format", format_handler::<C>),
        ("Relabel", relabel_handler::<C>),
    ];
    for (name, handler) in handlers {
        table
            .register_by_name(
                mem,
                DOS_LIBRARY_BASE,
                DOS_LVOS,
                "dos.library",
                name,
                handler,
            )
            .unwrap_or_else(|e| panic!("{name} should be in DOS_LVOS: {e}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{M68kCpu, TRAP_TABLE_END};
    use crate::dispatch::{Runtime, StartConfig};
    use crate::guestmem::write_c_string;
    use crate::memory::{AddressSpace, FlatMemory};
    use crate::vfs::{Vfs, VfsConfig};

    const RTS: u16 = 0x4E75;

    /// An argument of a call: a number, or a string the guest is given the
    /// address of.
    enum Arg<'a> {
        Value(u32),
        Text(&'a [u8]),
    }

    /// Runs one `dos.library` call at `lvo` with the arguments in `D1`..,
    /// in a runtime with the FFS test volume mounted as `DH0:` (writable if
    /// `writable`) and a host `SYS:`; returns `(D0, IoErr())`.
    fn call(lvo: i32, args: &[Arg<'_>], writable: bool) -> (u32, i32) {
        calls(&[(lvo, args)], writable)
    }

    /// Runs the calls one after another in one program; returns the last
    /// call's `(D0, IoErr())`.
    fn calls(sequence: &[(i32, &[Arg<'_>])], writable: bool) -> (u32, i32) {
        let mut words: Vec<u16> = Vec::new();
        let mut patches = Vec::new();
        for (lvo, args) in sequence {
            for (i, arg) in args.iter().enumerate() {
                let at = words.len();
                words.push(0x203C | ((i as u16 + 1) << 9)); // move.l #imm,Dn
                words.push(0);
                words.push(0);
                patches.push((at, arg));
            }
            words.push(0x4EA8 | 6); // jsr disp(a6)
            words.push(*lvo as u16);
        }
        words.push(RTS);

        let mut strings_at = TRAP_TABLE_END + words.len() as u32 * 2;
        let mut texts = Vec::new();
        for (at, arg) in patches {
            let value = match arg {
                Arg::Value(v) => *v,
                Arg::Text(text) => {
                    let addr = strings_at;
                    strings_at += text.len() as u32 + 1;
                    texts.push((addr, *text));
                    addr
                }
            };
            words[at + 1] = (value >> 16) as u16;
            words[at + 2] = value as u16;
        }

        let mut mem = FlatMemory::new(0x2_0000);
        for (i, w) in words.iter().enumerate() {
            mem.write_u16(TRAP_TABLE_END + i as u32 * 2, *w);
        }
        for (addr, text) in texts {
            write_c_string(&mut mem, addr, text);
        }
        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry: TRAP_TABLE_END,
                load_end: strings_at + 0x40,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        rt.set_vfs(
            Vfs::new(VfsConfig {
                volumes: vec![("SYS".to_string(), std::env::temp_dir())],
                cwd: "SYS:".to_string(),
                ..Default::default()
            })
            .expect("build vfs"),
        );
        let disk = crate::diskimage::MemBlockDevice::from_bytes(
            crate::ffsvol::tests::build_test_volume(),
            false,
        );
        let vol = crate::ffsvol::FfsVolume::open(
            std::rc::Rc::new(std::cell::RefCell::new(disk)),
            writable,
            None,
        )
        .unwrap();
        rt.dos
            .mount_device_volume("DH0", std::rc::Rc::new(std::cell::RefCell::new(vol)))
            .unwrap();
        let mut out = Vec::new();
        let d0 = rt.run(&mut out, None).expect("run should succeed") as u32;
        (d0, rt.dos.io_err())
    }

    const INHIBIT: i32 = -726;
    const FORMAT: i32 = -714;
    const RELABEL: i32 = -720;

    #[test]
    fn inhibit_and_uninhibit_a_device_volume() {
        for flag in [DOSTRUE, 0] {
            let (d0, err) = call(INHIBIT, &[Arg::Text(b"DH0:"), Arg::Value(flag)], true);
            assert_eq!((d0, err), (DOSTRUE, 0), "flag {flag:#x}");
        }
    }

    #[test]
    fn inhibit_then_format_through_dos_library_writes_the_volume_and_reports_success() {
        let inhibit = [Arg::Text(b"DH0:"), Arg::Value(DOSTRUE)];
        let format = [
            Arg::Text(b"DH0:"),
            Arg::Text(b"Fresh"),
            Arg::Value(0x444F_5301),
        ];
        let uninhibit = [Arg::Text(b"DH0:"), Arg::Value(0)];
        assert_eq!(
            calls(&[(INHIBIT, &inhibit), (FORMAT, &format)], true),
            (DOSTRUE, 0),
            "label in D2 and dostype in D3 reach the filesystem"
        );
        assert_eq!(
            calls(
                &[
                    (INHIBIT, &inhibit),
                    (FORMAT, &format),
                    (INHIBIT, &uninhibit)
                ],
                true
            ),
            (DOSTRUE, 0)
        );
    }

    #[test]
    fn a_volume_name_that_cannot_be_one_is_an_invalid_component_name() {
        for label in [&b"a:b"[..], b"a/b", &[b'x'; 31]] {
            let relabel = [Arg::Text(b"DH0:"), Arg::Text(label)];
            assert_eq!(call(RELABEL, &relabel, true), (DOSFALSE, 210), "{label:?}");
        }
        let thirty = [b'x'; 30];
        assert_eq!(
            call(RELABEL, &[Arg::Text(b"DH0:"), Arg::Text(&thirty)], true),
            (DOSTRUE, 0),
            "30 bytes is the most the root block holds"
        );
    }

    #[test]
    fn format_of_a_volume_that_is_not_inhibited_is_object_in_use() {
        let args = [
            Arg::Text(b"DH0:"),
            Arg::Text(b"Fresh"),
            Arg::Value(0x444F_5301),
        ];
        assert_eq!(call(FORMAT, &args, true), (DOSFALSE, 202));
    }

    #[test]
    fn relabel_a_device_volume_succeeds_and_a_read_only_one_is_write_protected() {
        let args = [Arg::Text(b"DH0:"), Arg::Text(b"Work")];
        assert_eq!(call(RELABEL, &args, true), (DOSTRUE, 0));
        assert_eq!(call(RELABEL, &args, false), (DOSFALSE, 214));
    }

    #[test]
    fn a_host_volume_is_not_a_disk_and_an_unknown_name_is_not_mounted() {
        for lvo in [INHIBIT, RELABEL] {
            assert_eq!(
                call(lvo, &[Arg::Text(b"SYS:"), Arg::Value(DOSTRUE)], true),
                (DOSFALSE, 209),
                "a host directory has nothing to inhibit or relabel (lvo {lvo})"
            );
            assert_eq!(
                call(lvo, &[Arg::Text(b"NOPE:"), Arg::Value(DOSTRUE)], true),
                (DOSFALSE, 218),
                "nothing by that name (lvo {lvo})"
            );
        }
        let args = [Arg::Text(b"SYS:"), Arg::Text(b"X"), Arg::Value(0x444F_5301)];
        assert_eq!(call(FORMAT, &args, true), (DOSFALSE, 209));
    }
}
