//! `console.device`, library unit only: `OpenDevice("console.device", -1)`
//! and `RawKeyConvert` (issue #425).
//!
//! # Why only unit -1
//!
//! Programs such as the Amiga Installer open `console.device` with unit
//! `-1` (`CONU_LIBRARY`) and no window, purely to get the device base
//! and call `RawKeyConvert` through it: "Used to get a pointer to the
//! device library vector which is returned in the io_Device field of
//! the IOStdReq block. No actual console is opened." (NDK 3.2
//! `console.doc`, `OpenDevice`). That part needs no display. The window
//! units (`0`, `1`, `3`) bind a console to an Intuition window and draw
//! into it, which a runtime with no display can't do, so they still fail
//! to open with `IOERR_OPENFAIL`, like every other device volamos can't
//! back (see [`crate::execio`]'s `OpenDevice`).
//!
//! # `RawKeyConvert` (LVO -48)
//!
//! `actual = RawKeyConvert(event, buffer, length, keyMap)`, `A0`/`A1`/
//! `D1`/`A2`: converts an `IECLASS_RAWKEY` input event to the bytes the
//! keymap gives it, or returns `-1` "if a buffer overflow was about to
//! occur" (`console.doc`). It is `keymap.library`'s `MapRawKey` by
//! another name, and [`crate::keymap`] does the converting for both:
//! `tools/keymapprobe/` found the two identical on real Kickstart 3.1 for
//! every single event it tried (8985 of them, every raw code under 25
//! qualifier sets and after each dead key under nine), and the older
//! `tools/rawkeyprobe/` output, committed as
//! `tests/data/console-rawkeyconvert-ks31.txt`, is still checked row by
//! row here. A `NULL` keyMap is the default keymap, or the one
//! `SetKeyMapDefault` installed; any other is read as a real `struct
//! KeyMap`. See [`crate::keymap`]'s module docs for the rules measured.
//!
//! The one difference is an event chain (`ie_NextEvent` non-`NULL`),
//! which `MapRawKey` ignores. `console.doc` doesn't say whether
//! `RawKeyConvert` walks it, and real Kickstart 3.1 handles chains
//! erratically: every shape tried returned `-1`, some after writing one
//! event's bytes, and a key event followed by an `IECLASS_NULL` event
//! with code `0` hung the machine. No program can depend on that, so a
//! chain stops the run with a [`DispatchError::HandlerFailed`] naming the
//! call, as does anything [`crate::keymap`] refuses.
//!
//! `CDInputHandler` (LVO -42) feeds input to console *windows*, so it
//! has nothing to act on here and fails as well, as does `DoIO`/`SendIO`
//! of any command on the unit -1 request (see `crate::exectask`).

use std::cell::RefCell;
use std::rc::Rc;

use crate::cpu::{AddressRegister, Cpu, DataRegister};
use crate::dispatch::{CONSOLE_DEVICE_BASE, DispatchError, HandlerContext, LibraryTable};
use crate::execio::{
    BeginIo, DeviceDriver, DeviceRegistry, IO_COMMAND_OFFSET, IO_DEVICE_OFFSET, IO_UNIT_OFFSET,
    IOERR_OPENFAIL, IoCall,
};
use crate::keymap::{IE_NEXT_EVENT, KeyEvent, KeymapState};
use crate::memory::AddressSpace;

/// The device's name, for `OpenDevice` and error reports.
pub(crate) const CONSOLE_NAME: &str = "console.device";

/// `_LVOCDInputHandler` (NDK `console_lib.i`).
const LVO_CD_INPUT_HANDLER: i32 = -42;
/// `_LVORawKeyConvert` (NDK `console_lib.i`).
const LVO_RAW_KEY_CONVERT: i32 = -48;

/// `CONU_LIBRARY` (NDK `devices/conunit.h`), as `OpenDevice`'s `D0`.
/// Real Kickstart stores it in `io_Unit` unchanged (`$FFFFFFFF`).
pub(crate) const CONU_LIBRARY: u32 = -1i32 as u32;

/// A failure of `handler`, as the call that hit it.
fn handler_failed(lvo: i32, handler: &str, message: String) -> DispatchError {
    DispatchError::HandlerFailed {
        library: CONSOLE_NAME.to_string(),
        lvo,
        handler_name: handler.to_string(),
        message,
    }
}

/// `RawKeyConvert` (`A0` = event, `A1` = buffer, `D1` = length, `A2` =
/// keymap). `D0` = the number of bytes written, or `-1` if they wouldn't
/// fit (nothing written then). See the module docs.
fn raw_key_convert_handler<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    keymap: &KeymapState,
) -> Result<(), DispatchError> {
    let fail = |message: String| handler_failed(LVO_RAW_KEY_CONVERT, "RawKeyConvert", message);
    let event = ctx.cpu.address_register(AddressRegister(0));
    if event == 0 {
        return Err(fail("event is NULL".to_string()));
    }
    let next = ctx.mem.read_u32(event + IE_NEXT_EVENT);
    if next != 0 {
        return Err(fail(format!(
            "event {event:#010x} has ie_NextEvent {next:#010x}: converting an event chain \
             is not implemented (real Kickstart 3.1 returns -1 for one, or hangs)"
        )));
    }
    let event = KeyEvent::read(&*ctx.mem, event);
    let bytes = crate::keymap::with_keymap(
        ctx,
        keymap,
        ctx.cpu.address_register(AddressRegister(2)),
        |mem, km| crate::keymap::map_raw_key(mem, km, &event),
    )
    .map_err(fail)?;
    crate::keymap::write_raw_key_result(ctx, &bytes, ctx.cpu.data_register(DataRegister(1)) as u16);
    Ok(())
}

/// `CDInputHandler` (`A0` = events, `A1` = device base): feeds input
/// events to console windows, which volamos doesn't have. Fails the run.
fn cd_input_handler<C: Cpu>(_ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    Err(handler_failed(
        LVO_CD_INPUT_HANDLER,
        "CDInputHandler",
        "console windows are not implemented, so there is nothing to feed input to".to_string(),
    ))
}

/// `console.device`'s `Open`: the library unit (`CONU_LIBRARY`) opens,
/// with no console, just the base whose `RawKeyConvert` vector the caller
/// wants; the window units fail with `IOERR_OPENFAIL` (see the module
/// docs).
fn console_open<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    ioreq: u32,
    unit: u32,
    _flags: u32,
) -> Result<i8, DispatchError> {
    if unit != CONU_LIBRARY {
        return Ok(IOERR_OPENFAIL);
    }
    ctx.mem
        .write_u32(ioreq + IO_DEVICE_OFFSET, CONSOLE_DEVICE_BASE);
    ctx.mem.write_u32(ioreq + IO_UNIT_OFFSET, CONU_LIBRARY);
    Ok(0)
}

/// `console.device`'s `Close`: nothing was opened.
fn console_close<C: Cpu>(
    _ctx: &mut HandlerContext<'_, C>,
    _ioreq: u32,
) -> Result<(), DispatchError> {
    Ok(())
}

/// `console.device`'s `BeginIO`: the library unit has no console to read
/// or write, so a command sent to it fails the run instead of quietly
/// returning `IOERR_NOCMD`.
fn console_begin_io<C: Cpu>(
    ctx: &mut HandlerContext<'_, C>,
    ioreq: u32,
    call: IoCall,
) -> Result<BeginIo, DispatchError> {
    Err(call.fail(format!(
        "command {} on console.device: only its library unit (-1) opens, for \
         RawKeyConvert, and it has no console to send commands to",
        ctx.mem.read_u16(ioreq + IO_COMMAND_OFFSET)
    )))
}

/// `console.device`'s `AbortIO`: no request is ever in progress.
fn console_abort_io<C: Cpu>(
    _ctx: &mut HandlerContext<'_, C>,
    _ioreq: u32,
) -> Result<u32, DispatchError> {
    Ok(0)
}

/// Registers `console.device` on [`CONSOLE_DEVICE_BASE`]: the device
/// itself, with its six standard vectors ([`crate::execio::register_device`]),
/// and its library vectors; `keymap` is `keymap.library`'s state, which
/// `RawKeyConvert` shares. Called from [`crate::dispatch::Runtime::new`].
pub(crate) fn register_console_handlers<C: Cpu + 'static>(
    table: &mut LibraryTable<C>,
    mem: &mut C::Memory,
    devices: &mut DeviceRegistry<C>,
    keymap: Rc<RefCell<KeymapState>>,
) {
    crate::execio::register_device(
        table,
        mem,
        devices,
        DeviceDriver {
            name: CONSOLE_NAME,
            base: CONSOLE_DEVICE_BASE,
            open: console_open::<C>,
            close: console_close::<C>,
            begin_io: console_begin_io::<C>,
            abort_io: console_abort_io::<C>,
            wait_io: crate::execio::wait_for_reply::<C>,
        },
    );
    table.register(
        mem,
        CONSOLE_DEVICE_BASE,
        LVO_CD_INPUT_HANDLER,
        CONSOLE_NAME,
        "CDInputHandler",
        cd_input_handler::<C>,
    );
    table.register(
        mem,
        CONSOLE_DEVICE_BASE,
        LVO_RAW_KEY_CONVERT,
        CONSOLE_NAME,
        "RawKeyConvert",
        move |ctx: &mut HandlerContext<'_, C>| raw_key_convert_handler(ctx, &keymap.borrow()),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{M68kCpu, TRAP_TABLE_END};
    use crate::dispatch::{EXEC_LIBRARY_BASE, Runtime, RuntimeError, StartConfig};
    use crate::execio::IO_ERROR_OFFSET;
    use crate::keymap::{HOST_DEFAULT, IE_CLASS, IE_CODE, IE_QUALIFIER, IECLASS_RAWKEY};
    use crate::memory::FlatMemory;

    /// `RawKeyConvert`'s bytes for one event over the default keymap.
    fn convert(class: u8, code: u16, qualifier: u16, prev1: (u8, u8)) -> Result<Vec<u8>, String> {
        let event = KeyEvent {
            class,
            code,
            qualifier,
            prev1,
            prev2: (0, 0),
        };
        crate::keymap::map_raw_key(&*HOST_DEFAULT, 0, &event)
    }

    /// The probe's output on real Kickstart 3.1 (see the module docs).
    const KS31: &str = include_str!("../tests/data/console-rawkeyconvert-ks31.txt");

    /// Every row of the probe, by label: the bytes it wrote (only the
    /// first `actual`; some rows dump more), or `None` for `-1`.
    fn measured() -> std::collections::HashMap<&'static str, Option<Vec<u8>>> {
        KS31.lines()
            .filter(|line| !line.starts_with('#'))
            .filter_map(|line| {
                let mut fields = line.split(' ');
                let label = fields.next()?;
                let actual: i32 = fields.next()?.parse().ok()?;
                let bytes = fields.map(|b| u8::from_str_radix(b, 16).unwrap());
                let written = usize::try_from(actual)
                    .ok()
                    .map(|n| bytes.take(n).collect());
                Some((label, written))
            })
            .collect()
    }

    fn hex(field: &str) -> u16 {
        u16::from_str_radix(field, 16).unwrap()
    }

    #[test]
    fn every_measured_key_and_qualifier_converts_as_on_kickstart_3_1() {
        let mut checked = 0;
        for (label, want) in measured() {
            // kCC/qQQQQ, or dDD/kCC/qQQQQ after dead key DD.
            let fields: Vec<&str> = label.split('/').collect();
            let (prev1, code, qualifier) = match fields[..] {
                [k, q] if k.starts_with('k') && q.starts_with('q') => {
                    ((0, 0), hex(&k[1..]), hex(&q[1..]))
                }
                [d, k, q] if d.starts_with('d') => {
                    ((hex(&d[1..]) as u8, 0x10), hex(&k[1..]), hex(&q[1..]))
                }
                _ => continue,
            };
            let got = convert(IECLASS_RAWKEY, code, qualifier, prev1)
                .unwrap_or_else(|e| panic!("{label}: {e}"));
            assert_eq!(Some(got), want, "{label}");
            checked += 1;
        }
        // 20 qualifier sets and 5 dead keys x 2, each x 128 raw codes.
        assert_eq!(checked, 0x80 * 30, "the whole probe table");
    }

    #[test]
    fn dead_key_variants_compose_as_on_kickstart_3_1() {
        let rows = measured();
        let e = |label: &str, prev1| {
            let got = convert(IECLASS_RAWKEY, 0x12, 0, prev1).unwrap();
            assert_eq!(Some(got), rows[label], "{label}");
        };
        e("ralt-d23-e", (0x23, 0x20));
        e("shiftalt-d23-e", (0x23, 0x11));
        // Only ie_Prev1 counts: Prev2 alone, or both, act as Prev1 alone.
        e("prev2-d23-e", (0, 0));
        e("double-d23-e", (0x23, 0x10));
        e("alta-e", (0x20, 0x10));
    }

    #[test]
    fn key_up_high_byte_and_non_key_events_give_nothing() {
        let rows = measured();
        for code in [0x0120, 0x01a0, 0x2120, 0xff20] {
            let got = convert(IECLASS_RAWKEY, code, 0, (0, 0)).unwrap();
            assert_eq!(Some(got), rows[format!("hi{code:04x}").as_str()]);
        }
        assert_eq!(rows["up-a"], Some(vec![]));
        assert_eq!(convert(IECLASS_RAWKEY, 0x20 | 0x80, 0, (0, 0)), Ok(vec![]));
        assert_eq!(rows["null-a"], Some(vec![]));
        assert_eq!(convert(0x00, 0x20, 0, (0, 0)), Ok(vec![]));
    }

    // --- the device through real trap dispatch ---

    const NAME: u32 = 0x1_8000;
    const IOREQ: u32 = 0x1_8100;
    const EVENT: u32 = 0x1_8200;
    const NEXT_EVENT: u32 = 0x1_8240;
    const BUF: u32 = 0x1_8300;

    /// `move.l #imm32,An` / `move.l #imm32,Dn`, each with its operand.
    fn move_a(words: &mut Vec<u16>, n: u16, imm: u32) {
        words.extend([0x207C | (n << 9), (imm >> 16) as u16, imm as u16]);
    }
    fn move_d(words: &mut Vec<u16>, n: u16, imm: u32) {
        words.extend([0x203C | (n << 9), (imm >> 16) as u16, imm as u16]);
    }

    /// `OpenDevice("console.device", unit, IOREQ, 0)`, then, if
    /// `convert_len` is set, `RawKeyConvert(EVENT, BUF, len, keymap)`
    /// through the `io_Device` the open returned. Exits with the last
    /// call's `D0`.
    fn program(unit: u32, convert: Option<(u32, u32)>) -> Vec<u16> {
        let mut words = Vec::new();
        move_a(&mut words, 6, EXEC_LIBRARY_BASE);
        move_a(&mut words, 0, NAME);
        move_d(&mut words, 0, unit);
        move_a(&mut words, 1, IOREQ);
        move_d(&mut words, 1, 0);
        words.extend([0x4EAE, (-444i16) as u16]); // jsr OpenDevice(a6)
        if let Some((len, keymap)) = convert {
            // movea.l IOREQ+io_Device,a6
            let io_device = IOREQ + IO_DEVICE_OFFSET;
            words.extend([0x2C79, (io_device >> 16) as u16, io_device as u16]);
            move_a(&mut words, 0, EVENT);
            move_a(&mut words, 1, BUF);
            move_d(&mut words, 1, len);
            move_a(&mut words, 2, keymap);
            words.extend([0x4EAE, LVO_RAW_KEY_CONVERT as i16 as u16]);
        }
        words.push(0x4E75); // rts
        words
    }

    /// Runs `words` with `EVENT` set up as a key-down of `code` under
    /// `qualifier` and `BUF` filled with `0xEE`.
    fn run(
        words: &[u16],
        code: u16,
        qualifier: u16,
    ) -> (Result<i32, RuntimeError>, Runtime<M68kCpu>) {
        run_with(words, code, qualifier, |_| {})
    }

    /// [`run`], after `setup` has had the memory.
    fn run_with(
        words: &[u16],
        code: u16,
        qualifier: u16,
        setup: impl FnOnce(&mut FlatMemory),
    ) -> (Result<i32, RuntimeError>, Runtime<M68kCpu>) {
        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        for (i, &w) in words.iter().enumerate() {
            mem.write_u16(entry + 2 * i as u32, w);
        }
        crate::guestmem::write_c_string(&mut mem, NAME, b"console.device");
        mem.write_u8(EVENT + IE_CLASS, IECLASS_RAWKEY);
        mem.write_u16(EVENT + IE_CODE, code);
        mem.write_u16(EVENT + IE_QUALIFIER, qualifier);
        for i in 0..8 {
            mem.write_u8(BUF + i, 0xEE);
        }
        setup(&mut mem);
        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                load_end: entry + 0x400,
                ..StartConfig::default()
            },
        );
        let result = rt.run(&mut Vec::new(), None);
        (result, rt)
    }

    fn buf(rt: &Runtime<M68kCpu>, n: u32) -> Vec<u8> {
        (0..n).map(|i| rt.memory().read_u8(BUF + i)).collect()
    }

    #[test]
    fn opening_unit_minus_one_hands_out_the_device_base() {
        let (result, rt) = run(&program(CONU_LIBRARY, None), 0, 0);
        assert_eq!(result.unwrap(), 0);
        assert_eq!(
            rt.memory().read_u32(IOREQ + IO_DEVICE_OFFSET),
            CONSOLE_DEVICE_BASE
        );
        // As on real Kickstart 3.1: io_Unit holds the unit, -1.
        assert_eq!(rt.memory().read_u32(IOREQ + IO_UNIT_OFFSET), CONU_LIBRARY);
        assert_eq!(rt.memory().read_u8(IOREQ + IO_ERROR_OFFSET), 0);
    }

    #[test]
    fn a_window_unit_still_fails_to_open() {
        let (result, rt) = run(&program(0, None), 0, 0);
        assert_eq!(result.unwrap(), -1, "IOERR_OPENFAIL");
        assert_eq!(rt.memory().read_u8(IOREQ + IO_ERROR_OFFSET) as i8, -1);
    }

    #[test]
    fn raw_key_convert_writes_the_keys_bytes() {
        let (result, rt) = run(&program(CONU_LIBRARY, Some((64, 0))), 0x20, 0x0001);
        assert_eq!(result.unwrap(), 1);
        assert_eq!(buf(&rt, 2), b"A\xee");
        // F1: CSI 0 ~.
        let (result, rt) = run(&program(CONU_LIBRARY, Some((3, 0))), 0x50, 0);
        assert_eq!(result.unwrap(), 3);
        assert_eq!(buf(&rt, 4), b"\x9b0~\xee");
    }

    #[test]
    fn raw_key_convert_returns_minus_one_and_writes_nothing_when_it_would_overflow() {
        // As measured: F1 (three bytes) into a two-byte buffer, 'a' into none.
        let (result, rt) = run(&program(CONU_LIBRARY, Some((2, 0))), 0x50, 0);
        assert_eq!(result.unwrap(), -1);
        assert_eq!(buf(&rt, 3), [0xEE; 3]);
        let (result, _) = run(&program(CONU_LIBRARY, Some((0, 0))), 0x20, 0);
        assert_eq!(result.unwrap(), -1);
    }

    fn failure_message(result: Result<i32, RuntimeError>, handler: &str) -> String {
        match result {
            Err(RuntimeError::Dispatch(DispatchError::HandlerFailed {
                handler_name,
                message,
                ..
            })) if handler_name == handler => message,
            other => panic!("expected a loud {handler} failure, got {other:?}"),
        }
    }

    #[test]
    fn an_event_chain_fails_the_run() {
        let mut words = program(CONU_LIBRARY, Some((64, 0)));
        // Link EVENT to a second event before the call: insert
        // `move.l #NEXT_EVENT,EVENT` (0x23FC imm32 abs32) at the start.
        let link = [
            0x23FC,
            (NEXT_EVENT >> 16) as u16,
            NEXT_EVENT as u16,
            (EVENT >> 16) as u16,
            EVENT as u16,
        ];
        words.splice(0..0, link);
        let (result, _) = run(&words, 0x20, 0);
        let message = failure_message(result, "RawKeyConvert");
        assert!(message.contains("ie_NextEvent"), "{message}");
    }

    #[test]
    fn a_command_on_the_library_unit_fails_the_run() {
        let mut words = program(CONU_LIBRARY, None);
        words.pop(); // rts
        // movea.l #IOREQ,a1; jsr DoIO(a6); rts -- A6 is still exec.
        words.extend([0x227C, (IOREQ >> 16) as u16, IOREQ as u16]);
        words.extend([0x4EAE, (-456i16) as u16, 0x4E75]);
        let (result, _) = run(&words, 0, 0);
        let message = failure_message(result, "DoIO");
        assert!(message.contains("console.device"), "{message}");
    }

    #[test]
    fn a_keymap_passed_in_is_read() {
        // The default keymap at KEYMAP, with raw key $20 ('a') changed to
        // a plain KC_NOQUAL entry giving 'Z'.
        const KEYMAP: u32 = 0x1_8400;
        let (result, rt) = run_with(&program(CONU_LIBRARY, Some((64, KEYMAP))), 0x20, 0, |mem| {
            for (i, byte) in crate::keymap::layout(KEYMAP).into_iter().enumerate() {
                mem.write_u8(KEYMAP + i as u32, byte);
            }
            let types = mem.read_u32(KEYMAP);
            let map = mem.read_u32(KEYMAP + 4);
            mem.write_u8(types + 0x20, 0);
            mem.write_u32(map + 4 * 0x20, u32::from(b'Z'));
        });
        assert_eq!(result.unwrap(), 1);
        assert_eq!(buf(&rt, 2), b"Z\xee");
    }
}
