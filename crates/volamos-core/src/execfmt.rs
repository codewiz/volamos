//! `exec.library` `RawDoFmt`: the "C-`printf`-like" formatter every
//! AmigaOS C startup library builds its own `sprintf`/`Printf` on top
//! of, per the NDK autodoc's own worked example. Real `RawDoFmt` calls
//! back into a guest-supplied `PutChProc` once per output character
//! (including a final `NUL`), so this handler is one of two in the
//! runtime that run a guest-supplied routine synchronously and resume
//! once it's done -- see [`start_put_ch_loop`]. `Supervisor` (below) is
//! the other, for the same underlying reason: both need a guest routine
//! to run to completion (and may make ordinary library calls along the
//! way) before the enclosing library call can itself return.
//!
//! # Format string syntax
//!
//! `%[flags][width[.limit]][length]type`, matching the NDK autodoc:
//! flag `-` (left justify; default is right justify, space-padded, or
//! zero-padded if `width` starts with `0`), `.limit` (max characters
//! taken from a `%s` string), length `l` (32-bit input; the default for
//! `d`/`u`/`x`/`c` is 16-bit -- `%s`/`%b` pointers are always 32-bit
//! regardless), and types `b` (`BSTR`-ish: a pointer to a length byte
//! followed by that many raw characters, no `NUL`; `NULL` is an empty
//! string), `d`/`u`/`x` (signed/unsigned decimal, hex), `s` (a `NUL`-
//! terminated string pointer, `NULL` is an empty string), `c`
//! (character), and `%%` for a literal `%`.
//!
//! `%b`'s exact semantics are the one place the NDK autodoc itself
//! hedges ("32-bit BPTR to byte count followed by byte string, *or*
//! NULL terminated byte string") -- implemented here as the more
//! commonly documented length-prefixed reading, since no known real
//! `C:` command corpus target uses `%b` at all.
//!
//! # Calling back into guest code from a handler
//!
//! Every character `RawDoFmt` produces -- literal format-string bytes,
//! substituted values, and the final `NUL` -- goes through the guest's
//! own `PutChProc(Char, PutChData)` (`D0` = char, `A3` = the pass-
//! through `PutChData`), a real m68k subroutine (`stuffChar` in the NDK
//! example: `move.b d0,(a3)+; rts`).
//!
//! An earlier implementation here executed `PutChProc` by stepping the
//! CPU itself, in a private loop -- which, per `crate::dispatch::
//! ContinuationStack`'s module doc, could not support the callee making
//! any further library call of its own (issue #192). [`start_put_ch_loop`]
//! instead chains one [`crate::dispatch::ContinuationStack::trampoline`]
//! call per output character (including the final `NUL`): the format
//! string is rendered up front, purely host-side (no guest calls needed
//! for that part), and then each byte is sent through a trampolined call
//! to `PutChProc`, with the continuation from one call kicking off the
//! next. This handler's own invocation returns as soon as the *first*
//! trampoline is queued; the rest of the loop runs as a sequence of
//! further handler dispatches (the `CONTINUATION_SLOT` stub, see that
//! type's docs), exactly like any other trampoline user -- there's
//! nothing RawDoFmt-specific about the mechanism, just about how many
//! times it's invoked in a row.

use crate::cpu::{AddressRegister, Cpu, DataRegister};
use crate::dispatch::{DispatchError, EXEC_LIBRARY_BASE, HandlerContext, LibraryTable};
use crate::guestmem::{addr_from_bptr, read_bstr, read_c_string};
use crate::lvos::exec::EXEC_LVOS;
use crate::memory::AddressSpace;

/// State threaded through the chain of trampolined `PutChProc` calls --
/// see [`start_put_ch_loop`]'s doc for the overall mechanism.
struct PutChLoopState {
    put_ch_proc: u32,
    /// The fully rendered output (from [`render_format`]), *not*
    /// including the final `NUL` -- `RawDoFmt` always sends that as one
    /// extra call after every byte here, see [`put_ch_loop_step`].
    rendered: Vec<u8>,
    /// Index into `rendered` of the next byte to send. `rendered.len()`
    /// itself means "send the final NUL next"; anything past that means
    /// the whole sequence is done.
    index: usize,
    /// `RawDoFmt`'s own `D0` result (one past the last data-stream byte
    /// consumed) -- computed once, up front, and written to `D0` only
    /// once the last `PutChProc` call has returned.
    final_data_ptr: u32,
    /// `RawDoFmt`'s own `A3` argument, which it gives back unchanged, as
    /// every library function does: callers such as `stuffChar` users find
    /// the start of their buffer there afterwards, while `PutChProc`
    /// advances its own copy.
    caller_a3: u32,
}

/// Runs one more step of the `PutChProc` chain [`start_put_ch_loop`]
/// started: sends the next pending byte (or the final `NUL`) through a
/// trampolined call to `PutChProc`, with this same function as the
/// continuation for the *next* step -- or, once every byte (including the
/// `NUL`) has been sent, writes `RawDoFmt`'s own `D0` result, restores the
/// caller's `A3` and finishes.
/// `put_ch_data` is `PutChProc`'s own `A3` result from the previous call
/// (or, for the very first call, `RawDoFmt`'s original `A3` argument) --
/// real `PutChProc`s like `stuffChar` mutate it (`(a3)+`-style) and expect
/// the next call to see the updated value.
fn put_ch_loop_step<C: Cpu + 'static>(
    ctx: &mut HandlerContext<'_, C>,
    mut state: PutChLoopState,
    put_ch_data: u32,
) -> Result<(), DispatchError> {
    if state.index > state.rendered.len() {
        ctx.cpu
            .set_data_register(DataRegister(0), state.final_data_ptr);
        ctx.cpu
            .set_address_register(AddressRegister(3), state.caller_a3);
        return Ok(());
    }

    let char_byte = state.rendered.get(state.index).copied().unwrap_or(0);
    state.index += 1;

    ctx.cpu
        .set_data_register(DataRegister(0), u32::from(char_byte));
    ctx.cpu
        .set_address_register(AddressRegister(3), put_ch_data);
    let put_ch_proc = state.put_ch_proc;
    ctx.continuations
        .trampoline(ctx.cpu, ctx.mem, put_ch_proc, move |ctx| {
            let put_ch_data = ctx.cpu.address_register(AddressRegister(3));
            put_ch_loop_step(ctx, state, put_ch_data)
        });
    Ok(())
}

/// Kicks off the `PutChProc` chain for `rendered` (plus the mandatory
/// trailing `NUL`), starting with `put_ch_data` = `RawDoFmt`'s own `A3`
/// argument. Returns as soon as the first trampolined call is queued --
/// the rest of the chain runs across further handler dispatches, see this
/// module's docs.
fn start_put_ch_loop<C: Cpu + 'static>(
    ctx: &mut HandlerContext<'_, C>,
    put_ch_proc: u32,
    put_ch_data: u32,
    rendered: Vec<u8>,
    final_data_ptr: u32,
) -> Result<(), DispatchError> {
    let state = PutChLoopState {
        put_ch_proc,
        rendered,
        index: 0,
        final_data_ptr,
        caller_a3: put_ch_data,
    };
    put_ch_loop_step(ctx, state, put_ch_data)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FmtType {
    Bstr,
    Decimal,
    Unsigned,
    Hex,
    Str,
    Char,
}

struct Directive {
    left_justify: bool,
    zero_pad: bool,
    width: usize,
    limit: Option<usize>,
    is_long: bool,
    ty: FmtType,
}

/// Largest field width / precision a format directive may ask for. Both
/// come from guest text: an unchecked `width * 10 + digit` overflowed
/// (`%99999999999999999999d` panicked a debug build and wrapped to a huge
/// allocation in release), and even an in-range `%2000000000d` meant a
/// 2 GB pad and ~2 billion `PutChProc` calls (issue #361). Nothing real
/// prints a field this wide.
const MAX_FIELD_WIDTH: usize = 4096;

/// Parses one `%...` directive starting right after the `%` at
/// `fmt[*pos]`, advancing `*pos` past it. `None` if `fmt[*pos]` isn't a
/// recognized type character at all (treated as a literal `%` followed
/// by that character, matching a lenient real-world reading rather than
/// erroring out).
fn parse_directive(fmt: &[u8], pos: &mut usize) -> Option<Directive> {
    let start = *pos;
    let mut left_justify = false;
    if fmt.get(*pos) == Some(&b'-') {
        left_justify = true;
        *pos += 1;
    }
    let zero_pad = fmt.get(*pos) == Some(&b'0');
    let mut width = 0usize;
    while let Some(&c) = fmt.get(*pos) {
        if c.is_ascii_digit() {
            width = (width * 10 + (c - b'0') as usize).min(MAX_FIELD_WIDTH);
            *pos += 1;
        } else {
            break;
        }
    }
    let mut limit = None;
    if fmt.get(*pos) == Some(&b'.') {
        *pos += 1;
        let mut n = 0usize;
        let mut any = false;
        while let Some(&c) = fmt.get(*pos) {
            if c.is_ascii_digit() {
                n = (n * 10 + (c - b'0') as usize).min(MAX_FIELD_WIDTH);
                *pos += 1;
                any = true;
            } else {
                break;
            }
        }
        if any {
            limit = Some(n);
        }
    }
    let is_long = if fmt.get(*pos) == Some(&b'l') {
        *pos += 1;
        true
    } else {
        false
    };
    let ty = match fmt.get(*pos) {
        Some(b'b') => FmtType::Bstr,
        Some(b'd') => FmtType::Decimal,
        Some(b'u') => FmtType::Unsigned,
        Some(b'x') => FmtType::Hex,
        Some(b's') => FmtType::Str,
        Some(b'c') => FmtType::Char,
        _ => {
            *pos = start;
            return None;
        }
    };
    *pos += 1;
    Some(Directive {
        left_justify,
        zero_pad,
        width,
        limit,
        is_long,
        ty,
    })
}

/// Formats one directive's substituted text (the raw characters,
/// *before* width padding) given the raw value/bytes already read off
/// the data stream.
fn format_value(
    ty: FmtType,
    is_long: bool,
    raw: u32,
    string_bytes: &[u8],
    limit: Option<usize>,
) -> Vec<u8> {
    match ty {
        FmtType::Decimal => {
            let v: i32 = if is_long {
                raw as i32
            } else {
                (raw as u16) as i16 as i32
            };
            v.to_string().into_bytes()
        }
        FmtType::Unsigned => {
            let v: u32 = if is_long { raw } else { u32::from(raw as u16) };
            v.to_string().into_bytes()
        }
        FmtType::Hex => {
            let v: u32 = if is_long { raw } else { u32::from(raw as u16) };
            // Uppercase, matching real `RawDoFmt` -- verified against
            // real Kickstart 3.1 (40.72) via Copperline: amitools'
            // `test/bin/math_fast_gcc` (`RawDoFmt`-based `Printf`)
            // prints `FA000069`/`FFFFFF7F`/etc., not lowercase (issue
            // #48, resolved).
            format!("{v:X}").into_bytes()
        }
        FmtType::Char => {
            vec![raw as u8]
        }
        FmtType::Str | FmtType::Bstr => {
            let mut bytes = string_bytes.to_vec();
            if let Some(n) = limit {
                bytes.truncate(n);
            }
            bytes
        }
    }
}

fn pad(mut text: Vec<u8>, width: usize, left_justify: bool, zero_pad: bool) -> Vec<u8> {
    if text.len() >= width {
        return text;
    }
    let fill = if zero_pad && !left_justify {
        b'0'
    } else {
        b' '
    };
    let pad_len = width - text.len();
    if left_justify {
        text.extend(std::iter::repeat_n(b' ', pad_len));
        text
    } else {
        let mut out = vec![fill; pad_len];
        out.append(&mut text);
        out
    }
}

/// The pure formatting core shared by `RawDoFmt` (which then streams the
/// result through a real guest `PutChProc` callback -- see
/// [`raw_do_fmt_handler`]) and `dos.library`'s `VPrintf`/`VFPrintf`
/// (`crate::dosprintf`, which just writes the result to a file/`Output()`
/// directly -- no guest callback involved for those). Renders `fmt`
/// against the data stream starting at `data_ptr`, returning the
/// rendered bytes (*not* including the final `NUL` `RawDoFmt` itself
/// always sends through `PutChProc` -- callers that need that behavior
/// add it themselves) and the data-stream pointer one past the last byte
/// consumed (`RawDoFmt`'s own `D0` result).
pub(crate) fn render_format(
    mem: &dyn AddressSpace,
    fmt: &[u8],
    mut data_ptr: u32,
) -> (Vec<u8>, u32) {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < fmt.len() {
        if fmt[i] != b'%' {
            out.push(fmt[i]);
            i += 1;
            continue;
        }
        i += 1;
        if fmt.get(i) == Some(&b'%') {
            out.push(b'%');
            i += 1;
            continue;
        }
        let Some(dir) = parse_directive(fmt, &mut i) else {
            out.push(b'%');
            continue;
        };

        let (raw, string_bytes) = match dir.ty {
            FmtType::Str => {
                let ptr = mem.read_u32(data_ptr);
                data_ptr = data_ptr.wrapping_add(4);
                let bytes = if ptr == 0 {
                    Vec::new()
                } else {
                    read_c_string(mem, ptr)
                };
                (0, bytes)
            }
            FmtType::Bstr => {
                // `%b`'s data-list entry is a BPTR, not a byte address --
                // needs `addr_from_bptr` (`<< 2`) before it can be read
                // like any other pointer. Confirmed against real
                // Kickstart 3.1 hardware via Copperline (issue #45):
                // amitools' exec_rawdofmt_gcc's `BStr: 'Hoi!'` only comes
                // out right once the BPTR is actually converted.
                let bptr = mem.read_u32(data_ptr);
                data_ptr = data_ptr.wrapping_add(4);
                let bytes = if bptr == 0 {
                    Vec::new()
                } else {
                    read_bstr(mem, addr_from_bptr(bptr))
                };
                (0, bytes)
            }
            _ => {
                let value = if dir.is_long {
                    let v = mem.read_u32(data_ptr);
                    data_ptr = data_ptr.wrapping_add(4);
                    v
                } else {
                    let v = mem.read_u16(data_ptr);
                    data_ptr = data_ptr.wrapping_add(2);
                    u32::from(v)
                };
                (value, Vec::new())
            }
        };

        let text = format_value(dir.ty, dir.is_long, raw, &string_bytes, dir.limit);
        let text = pad(text, dir.width, dir.left_justify, dir.zero_pad);
        out.extend(text);
    }
    (out, data_ptr)
}

/// `RawDoFmt` (`A0` = format string, `A1` = data stream, `A2` =
/// `PutChProc` (`0` from V45.1: the default `stuffChar`, which stores the
/// characters at `PutChData`), `A3` =
/// `PutChData`). `D0` = one past the last data-stream byte consumed
/// (matching real V36+ `RawDoFmt`).
fn raw_do_fmt_handler<C: Cpu + 'static>(
    ctx: &mut HandlerContext<'_, C>,
) -> Result<(), DispatchError> {
    let fmt_addr = ctx.cpu.address_register(AddressRegister(0));
    let data_ptr = ctx.cpu.address_register(AddressRegister(1));
    let put_ch_proc = ctx.cpu.address_register(AddressRegister(2));
    let put_ch_data = ctx.cpu.address_register(AddressRegister(3));

    let fmt = read_c_string(ctx.mem, fmt_addr);
    let (rendered, final_data_ptr) = render_format(ctx.mem, &fmt, data_ptr);

    if put_ch_proc == 0 {
        if put_ch_data == 0 {
            // A buffer at address 0 is a caller that never set PutChData:
            // the bytes would land on the exception vectors.
            return Err(DispatchError::HandlerFailed {
                library: "exec.library".to_string(),
                lvo: -522,
                handler_name: "RawDoFmt".to_string(),
                message: "PutChProc and PutChData are both NULL: nowhere to put the text"
                    .to_string(),
            });
        }
        // "Starting with V45.1, this pointer may be NULL. In that case, the
        // default "stuffChar" procedure shown below is used": `move.b
        // d0,(a3)+; rts` (NDK 3.2 `exec.doc`), so the text, and the NUL the
        // procedure is always called with at the end, go to the buffer
        // `PutChData` points at -- `sprintf` without writing the procedure.
        // `A3` comes back unchanged, as it does for a real procedure. (A
        // Kickstart 3.1 `exec`, V40, has no such fallback and would call
        // address 0; this runtime answers the V45.1 way whatever version it
        // presents, for the programs written for 3.2 and AROS.)
        for (i, &byte) in rendered.iter().chain(std::iter::once(&0)).enumerate() {
            ctx.mem.write_u8(put_ch_data.wrapping_add(i as u32), byte);
        }
        ctx.cpu.set_data_register(DataRegister(0), final_data_ptr);
        return Ok(());
    }
    // "the procedure is called with a NULL Char at the end of the
    // format string" -- always, even though the NUL itself is never
    // part of `rendered`; put_ch_loop_step accounts for that extra call.
    start_put_ch_loop(ctx, put_ch_proc, put_ch_data, rendered, final_data_ptr)
}

/// `exec.library`'s `Supervisor` (LVO -30: `A5` = a routine to call in
/// supervisor mode, `struct { LONG (*)() }`). `D0` = whatever the
/// routine itself left in `D0`.
///
/// Real `Supervisor` elevates to supervisor mode, calls the routine
/// (preserving every register the caller had set except `PC`/`SP`,
/// which the call/return sequence naturally handles), and drops back to
/// the caller's original privilege level on return -- the routine sees
/// (and, other than `D0`, can freely leave changed in) the same
/// registers the caller had.
///
/// **The routine must terminate with `RTE`, not `RTS`** -- the real,
/// documented `Supervisor` contract (confirmed the hard way: an early
/// implementation here pushed a plain `RTS`-style return address, and
/// the real `CPU` command's routine promptly executed a bare `rte`
/// with nothing valid on the stack, sending the program counter
/// straight off the end of guest memory).
///
/// The routine is entered the way real `Supervisor` enters it, through
/// an exception: [`Cpu::push_exception_frame`] switches to supervisor
/// mode and the supervisor stack and pushes the frame the emulated CPU
/// model's own `RTE` pops (a format 0 frame on a 68010 and later, whose
/// `RTE` reads a format word the 68000's 6-byte frame does not have),
/// returning straight to the caller in its own `SR`. Nothing in this
/// runtime waits for the routine to return: it runs in the ordinary
/// dispatch loop, so it can make library calls of its own (issue #192:
/// `ixemul.library`'s `expunge()` cleanup does), and its `RTE` may go
/// somewhere else entirely -- `ixemul.library`'s `longjmp()` is a
/// `Supervisor` routine that rewrites the frame's `PC` and `SR` and sets
/// `USP`, so that its `RTE` lands at the `setjmp()` in user mode.
fn supervisor_handler<C: Cpu + 'static>(
    ctx: &mut HandlerContext<'_, C>,
) -> Result<(), DispatchError> {
    let routine = ctx.cpu.address_register(AddressRegister(5));
    // The caller's `jsr -30(a6)` left its return address on top of its
    // stack, where Runtime::run's post-dispatch `rts` would pop it: it
    // goes into the exception frame instead, for the routine's `RTE`.
    let sp = ctx.cpu.address_register(AddressRegister(7));
    let return_pc = ctx.mem.read_u32(sp);
    let caller_sp = sp.wrapping_add(4);
    // That return address is popped here, not by an `rts` the sanitizer's call
    // stack would see (the generic epilogue is skipped in supervisor mode):
    // the call is over as far as it is concerned.
    // (Only if it was made from user mode: a call from supervisor mode is not
    // one the sanitizer's call stack saw, as its stack is not the tracked one.)
    if ctx.cpu.sr() & 0x2000 == 0
        && let Some(shadow) = ctx.mem.shadow_mut()
    {
        shadow.check_return(sp, return_pc);
    }
    ctx.cpu.set_address_register(AddressRegister(7), caller_sp);
    ctx.cpu.push_exception_frame(ctx.mem, return_pc);
    // The post-dispatch `rts` enters the routine, on top of the frame.
    let sp = ctx.cpu.address_register(AddressRegister(7)).wrapping_sub(4);
    ctx.cpu.set_address_register(AddressRegister(7), sp);
    if let Some(shadow) = ctx.mem.shadow_mut() {
        // The routine runs as supervisor code until its `RTE` pops the
        // frame back to the caller's stack: see
        // `ShadowMap::begin_supervisor`. Its stack, the supervisor stack, is
        // not the one the sanitizer tracks, which is left as the caller had
        // it (issue #422).
        shadow.begin_supervisor(caller_sp);
    }
    ctx.mem.write_u32(sp, routine);
    Ok(())
}

/// `RawPutChar` (LVO -516, `D0` = character): the ROM's low-level debug
/// output primitive -- on real hardware it writes one byte to the
/// built-in serial port (9600 baud), and it's what `kprintf`-style
/// debugging macros build their output on. The established API-level-
/// emulation convention (vamos does the same) is to map serial debug
/// output to host **stderr** -- deliberately not `ctx.out`, which is the
/// guest's *stdout* (`Output()`): a real machine keeps debug chatter on
/// a separate wire from console output, and mixing them would corrupt
/// output-comparison tests against the real-Kickstart oracle.
///
/// A NUL is not sent, as in the ROM: `kprintf` passes this function to
/// `RawDoFmt`, which ends its output with one.
fn raw_put_char_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let ch = ctx.cpu.data_register(DataRegister(0)) as u8;
    if ch == 0 {
        return Ok(());
    }
    use std::io::Write as _;
    let _ = std::io::stderr().write_all(&[ch]);
    Ok(())
}

/// `RawIOInit` (LVO -504, no args): initializes the debug serial port's
/// baud rate on real hardware. Nothing to initialize here -- stderr is
/// always ready.
fn raw_io_init_handler<C: Cpu>(_ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    Ok(())
}

/// `RawMayGetChar` (LVO -510, no args): polls the debug serial port for
/// an input character, `D0` = the character or `-1` for none. This
/// runtime has no debug serial input; "no character available" is the
/// honest, documented answer every call.
fn raw_may_get_char_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    ctx.cpu.set_data_register(DataRegister(0), 0xFFFF_FFFF);
    Ok(())
}

/// Registers `RawDoFmt`/`Supervisor` (and the `RawIOInit`/
/// `RawMayGetChar`/`RawPutChar` debug-serial trio) onto
/// [`EXEC_LIBRARY_BASE`], looked up by name through [`EXEC_LVOS`].
/// Called from [`crate::dispatch::Runtime::new`] alongside the other
/// `exec.library` registrations.
pub fn register_execfmt_handlers<C: Cpu + 'static>(
    table: &mut LibraryTable<C>,
    mem: &mut C::Memory,
) {
    table
        .register_by_name(
            mem,
            EXEC_LIBRARY_BASE,
            EXEC_LVOS,
            "exec.library",
            "RawDoFmt",
            raw_do_fmt_handler::<C>,
        )
        .unwrap_or_else(|e| panic!("RawDoFmt should be in EXEC_LVOS: {e}"));
    table
        .register_by_name(
            mem,
            EXEC_LIBRARY_BASE,
            EXEC_LVOS,
            "exec.library",
            "Supervisor",
            supervisor_handler::<C>,
        )
        .unwrap_or_else(|e| panic!("Supervisor should be in EXEC_LVOS: {e}"));
    table
        .register_by_name(
            mem,
            EXEC_LIBRARY_BASE,
            EXEC_LVOS,
            "exec.library",
            "RawPutChar",
            raw_put_char_handler::<C>,
        )
        .unwrap_or_else(|e| panic!("RawPutChar should be in EXEC_LVOS: {e}"));
    table
        .register_by_name(
            mem,
            EXEC_LIBRARY_BASE,
            EXEC_LVOS,
            "exec.library",
            "RawIOInit",
            raw_io_init_handler::<C>,
        )
        .unwrap_or_else(|e| panic!("RawIOInit should be in EXEC_LVOS: {e}"));
    table
        .register_by_name(
            mem,
            EXEC_LIBRARY_BASE,
            EXEC_LVOS,
            "exec.library",
            "RawMayGetChar",
            raw_may_get_char_handler::<C>,
        )
        .unwrap_or_else(|e| panic!("RawMayGetChar should be in EXEC_LVOS: {e}"));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{M68kCpu, TRAP_TABLE_END};
    use crate::dispatch::{Runtime, StartConfig};
    use crate::guestmem::write_c_string;
    use crate::memory::FlatMemory;

    fn move_imm_to_a(n: u16) -> u16 {
        0x207C | (n << 9)
    }
    fn move_imm_to_d(n: u16) -> u16 {
        0x203C | (n << 9)
    }
    fn movea_exec_base_to_a6() -> [u16; 3] {
        [
            move_imm_to_a(6),
            (EXEC_LIBRARY_BASE >> 16) as u16,
            EXEC_LIBRARY_BASE as u16,
        ]
    }
    fn jsr_disp16_a6(disp: i32) -> [u16; 2] {
        [0x4EAE, disp as u16]
    }
    const RTS: u16 = 0x4E75;
    const STUFF_CHAR: [u16; 2] = [0x16C0, 0x4E75]; // move.b d0,(a3)+ ; rts

    #[test]
    fn end_to_end_debug_serial_trio_dispatches_and_reports_no_input() {
        // RawIOInit, RawPutChar('X') (lands on host stderr -- not
        // asserted here, the harness only captures the guest's stdout),
        // then RawMayGetChar, whose documented no-character -1 becomes
        // the exit code.
        let mut words = movea_exec_base_to_a6().to_vec();
        words.extend_from_slice(&jsr_disp16_a6(-504)); // RawIOInit
        words.extend_from_slice(&[move_imm_to_d(0), 0, b'X' as u16]);
        words.extend_from_slice(&jsr_disp16_a6(-516)); // RawPutChar
        words.extend_from_slice(&jsr_disp16_a6(-510)); // RawMayGetChar
        words.push(RTS);
        let mut rt = runtime_with_program(&words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, -1, "RawMayGetChar should report no input pending");
        assert!(out.is_empty(), "debug output must not leak into stdout");
    }

    #[test]
    fn bstr_format_converts_the_bptr_to_a_real_address() {
        // Verified against real Kickstart 3.1 (40.72) via Copperline
        // (issue #45): amitools' test/bin/exec_rawdofmt_gcc builds its
        // %b argument via `MKBADDR(bstr)` (a real BPTR, `addr >> 2`),
        // and real RawDoFmt renders it as `Hoi!` from the BSTR
        // `"\x04Hoi!"`. Using the BPTR as a raw byte address instead of
        // converting it first (the original bug) reads garbage.
        let mut mem = FlatMemory::new(0x1000);
        let bstr_addr = 0x100u32;
        mem.write_u8(bstr_addr, 4);
        for (i, b) in b"Hoi!".iter().enumerate() {
            mem.write_u8(bstr_addr + 1 + i as u32, *b);
        }
        let bptr = crate::guestmem::bptr_from_addr(bstr_addr);
        write_c_string(&mut mem, 0x300, b"%b");
        mem.write_u32(0x400, bptr);
        let (rendered, _) = render_format(&mem, &read_c_string(&mem, 0x300), 0x400);
        assert_eq!(rendered, b"Hoi!");
    }

    #[test]
    fn hex_format_is_uppercase() {
        // Verified against real Kickstart 3.1 (40.72) via Copperline
        // (issue #48): amitools' test/bin/math_fast_gcc -- a real
        // RawDoFmt-based Printf("%08lx", ...) -- prints e.g. `FA000069`
        // on real hardware, not lowercase.
        let mut mem = FlatMemory::new(0x1000);
        write_c_string(&mut mem, 0x100, b"%08lx");
        mem.write_u32(0x200, 0xFA00_0069);
        let (rendered, _) = render_format(&mem, &read_c_string(&mem, 0x100), 0x200);
        assert_eq!(rendered, b"FA000069");
    }

    fn runtime_with_program(words: &[u16]) -> Runtime<M68kCpu> {
        runtime_with_program_on(words, M68kCpu::new())
    }

    fn runtime_with_program_on(words: &[u16], cpu: M68kCpu) -> Runtime<M68kCpu> {
        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, TRAP_TABLE_END, words);
        Runtime::new(
            cpu,
            mem,
            StartConfig {
                entry: TRAP_TABLE_END,
                load_end: TRAP_TABLE_END + (words.len() as u32) * 2 + 64,
                args: Vec::new(),
                ..StartConfig::default()
            },
        )
    }

    fn load_words(mem: &mut FlatMemory, addr: u32, words: &[u16]) {
        let mut offset = addr;
        for &w in words {
            mem.write_u16(offset, w);
            offset += 2;
        }
    }

    /// `sprintf("%s have %ld eyes.", "Fish", 2)` into a guest buffer,
    /// via the exact `stuffChar` idiom the NDK autodoc's own example
    /// uses -- this is the shape virtually every real AmigaOS C
    /// program's RawDoFmt usage takes.
    #[test]
    fn end_to_end_sprintf_style_formatting() {
        let mut words = movea_exec_base_to_a6().to_vec();

        let fmt_idx = words.len();
        words.push(move_imm_to_a(0)); // A0 = format string
        words.push(0);
        words.push(0);
        let data_idx = words.len();
        words.push(move_imm_to_a(1)); // A1 = data stream
        words.push(0);
        words.push(0);
        let putch_idx = words.len();
        words.push(move_imm_to_a(2)); // A2 = PutChProc (stuffChar)
        words.push(0);
        words.push(0);
        let out_idx = words.len();
        words.push(move_imm_to_a(3)); // A3 = PutChData (output buffer)
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-522)); // RawDoFmt(a6)
        words.push(RTS);

        // stuffChar lives in dead-code space *after* the main flow's own
        // RTS -- it must only ever be reached via RawDoFmt's callout,
        // never by falling into it from sequential execution.
        let stuff_char_idx = words.len();
        words.extend_from_slice(&STUFF_CHAR);
        let stuff_char_addr = TRAP_TABLE_END + (stuff_char_idx as u32) * 2;

        let fmt_str = b"%s have %ld eyes.";
        let name_str = b"Fish";
        let fmt_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        let name_addr = fmt_addr + fmt_str.len() as u32 + 1;
        let data_addr = (name_addr + name_str.len() as u32 + 1 + 3) & !3;
        let out_addr = data_addr + 16;

        words[fmt_idx + 1] = (fmt_addr >> 16) as u16;
        words[fmt_idx + 2] = fmt_addr as u16;
        words[data_idx + 1] = (data_addr >> 16) as u16;
        words[data_idx + 2] = data_addr as u16;
        words[putch_idx + 1] = (stuff_char_addr >> 16) as u16;
        words[putch_idx + 2] = stuff_char_addr as u16;
        words[out_idx + 1] = (out_addr >> 16) as u16;
        words[out_idx + 2] = out_addr as u16;

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, TRAP_TABLE_END, &words);
        write_c_string(&mut mem, fmt_addr, fmt_str);
        write_c_string(&mut mem, name_addr, name_str);
        // Data stream: %s reads a 4-byte pointer, %ld reads a 4-byte long.
        mem.write_u32(data_addr, name_addr);
        mem.write_u32(data_addr + 4, 2);

        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry: TRAP_TABLE_END,
                load_end: out_addr + 64,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        let mut out = Vec::new();
        rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(read_c_string(rt.memory(), out_addr), b"Fish have 2 eyes.");
    }

    /// `RawDoFmt` with a NULL `PutChProc` (V45.1+) stores the text, and its
    /// NUL, at `PutChData`, as the default `stuffChar` does, and `A3` is not
    /// moved.
    #[test]
    fn null_put_ch_proc_stuffs_the_text_at_put_ch_data() {
        let fmt_str = b"%s have %ld eyes.";
        let name_str = b"Fish";
        let mut words = movea_exec_base_to_a6().to_vec();
        let fmt_addr = 0x1_0000u32;
        let name_addr = 0x1_0040u32;
        let data_addr = 0x1_0080u32;
        let out_addr = 0x1_0100u32;
        for (reg, addr) in [(0u16, fmt_addr), (1, data_addr), (3, out_addr)] {
            words.extend_from_slice(&[move_imm_to_a(reg), (addr >> 16) as u16, addr as u16]);
        }
        words.extend_from_slice(&[move_imm_to_a(2), 0, 0]); // A2 = NULL PutChProc
        words.extend_from_slice(&jsr_disp16_a6(-522)); // RawDoFmt
        words.push(RTS);

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, TRAP_TABLE_END, &words);
        write_c_string(&mut mem, fmt_addr, fmt_str);
        write_c_string(&mut mem, name_addr, name_str);
        mem.write_u32(data_addr, name_addr);
        mem.write_u32(data_addr + 4, 2);
        for i in 0..32 {
            mem.write_u8(out_addr + i, 0xEE); // so a missing NUL shows
        }
        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry: TRAP_TABLE_END,
                load_end: TRAP_TABLE_END + 0x100,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        let d0 = rt.run(&mut Vec::new(), None).expect("run should succeed");
        assert_eq!(read_c_string(rt.memory(), out_addr), b"Fish have 2 eyes.");
        assert_eq!(
            rt.memory().read_u8(out_addr + 18),
            0xEE,
            "nothing past the NUL"
        );
        assert_eq!(d0 as u32, data_addr + 8, "D0: one past the data consumed");
        assert_eq!(rt.cpu().address_register(AddressRegister(3)), out_addr);
    }

    /// `RawDoFmt` gives `A3` back as it got it, although `stuffChar`
    /// advanced it once per character: libnix's `__checkstack` takes the
    /// `strlen()` of the buffer through the `A3` it passed, and printed
    /// what followed the string too.
    #[test]
    fn raw_do_fmt_preserves_a3() {
        let mut words = movea_exec_base_to_a6().to_vec();
        let fmt_idx = words.len();
        words.extend_from_slice(&[move_imm_to_a(0), 0, 0]); // A0 = format string
        let putch_idx = words.len();
        words.extend_from_slice(&[move_imm_to_a(2), 0, 0]); // A2 = stuffChar
        let out_idx = words.len();
        words.extend_from_slice(&[move_imm_to_a(3), 0, 0]); // A3 = output buffer
        words.extend_from_slice(&jsr_disp16_a6(-522)); // RawDoFmt
        words.push(0x200B); // move.l a3,d0: the exit code
        words.push(RTS);
        let stuff_char_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        words.extend_from_slice(&STUFF_CHAR);

        let fmt_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        let out_addr = (fmt_addr + 16) & !3;
        for (idx, addr) in [
            (fmt_idx, fmt_addr),
            (putch_idx, stuff_char_addr),
            (out_idx, out_addr),
        ] {
            words[idx + 1] = (addr >> 16) as u16;
            words[idx + 2] = addr as u16;
        }

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, TRAP_TABLE_END, &words);
        write_c_string(&mut mem, fmt_addr, b"used 42");
        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry: TRAP_TABLE_END,
                load_end: out_addr + 64,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(read_c_string(rt.memory(), out_addr), b"used 42");
        assert_eq!(
            code as u32, out_addr,
            "A3 must point at the buffer's start again"
        );
    }

    // --- Supervisor ---

    #[test]
    fn supervisor_runs_the_routine_and_returns_its_d0_via_rte() {
        // The real, documented contract: the routine must end with RTE,
        // not RTS (see supervisor_handler's doc comment for why -- an
        // early implementation here got this wrong and the real CPU
        // command's own Supervisor routine sent PC off the end of guest
        // memory as a result).
        let mut words = movea_exec_base_to_a6().to_vec();
        let routine_idx = words.len();
        words.push(move_imm_to_a(5)); // A5 = routine (patched)
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-30)); // Supervisor(a6)
        words.push(RTS);

        // moveq #42,d0 ; rte
        const ROUTINE: [u16; 2] = [0x702A, 0x4E73];
        let routine_idx_words = words.len();
        words.extend_from_slice(&ROUTINE);
        let routine_addr = TRAP_TABLE_END + (routine_idx_words as u32) * 2;
        words[routine_idx + 1] = (routine_addr >> 16) as u16;
        words[routine_idx + 2] = routine_addr as u16;

        let mut rt = runtime_with_program(&words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, 42);
    }

    #[test]
    fn supervisor_routine_may_use_the_vector_table_but_the_caller_may_not_71() {
        // Issue #71: with --sanitize-lowmem, a Supervisor() routine
        // installing a vector (what supervisor code is for) is not a NULL
        // dereference, and the exemption ends when its RTE lands back in
        // the caller.
        let mut words = movea_exec_base_to_a6().to_vec();
        let routine_idx = words.len();
        words.push(move_imm_to_a(5)); // A5 = routine (patched)
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-30)); // Supervisor(a6)
        words.extend_from_slice(&[0x21C0, 0x002C]); // user code: move.l d0,($2C).w
        words.push(RTS);

        // The routine: moveq #7,d0 ; move.l d0,($2C).w ; rte
        let routine_idx_words = words.len();
        words.extend_from_slice(&[0x7007, 0x21C0, 0x002C, 0x4E73]);
        let routine_addr = TRAP_TABLE_END + (routine_idx_words as u32) * 2;
        words[routine_idx + 1] = (routine_addr >> 16) as u16;
        words[routine_idx + 2] = routine_addr as u16;
        let user_store_pc = TRAP_TABLE_END + ((routine_idx + 3 + 2) as u32) * 2;

        let mut rt = runtime_with_program(&words);
        {
            let mem = rt.memory_mut();
            mem.enable_sanitizer();
            let shadow = mem.shadow_mut().unwrap();
            shadow.report_low_memory = true;
        }
        rt.run(&mut Vec::new(), None).expect("run should succeed");

        let violations = rt.memory().shadow().unwrap().violations();
        // Only the caller's own store is reported -- the routine's is not.
        // (A 68000 splits the longword into two word stores.)
        assert!(!violations.is_empty(), "the caller's store went unreported");
        assert!(
            violations.iter().all(|v| v.pc == user_store_pc),
            "only the caller's store should report, got {violations:?}"
        );
    }

    #[test]
    fn supervisor_preserves_registers_the_routine_did_not_touch() {
        let mut words = movea_exec_base_to_a6().to_vec();
        words.push(move_imm_to_d(1)); // D1 = 0x1234 -- must survive
        words.push(0);
        words.push(0x1234);
        let routine_idx = words.len();
        words.push(move_imm_to_a(5)); // A5 = routine (patched)
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-30)); // Supervisor(a6)
        words.push(0x2001); // move.l d1,d0 -- exit code proves D1 survived
        words.push(RTS);

        // A no-op routine that only RTEs straight back.
        const ROUTINE: [u16; 1] = [0x4E73]; // rte
        let routine_idx_words = words.len();
        words.extend_from_slice(&ROUTINE);
        let routine_addr = TRAP_TABLE_END + (routine_idx_words as u32) * 2;
        words[routine_idx + 1] = (routine_addr >> 16) as u16;
        words[routine_idx + 2] = routine_addr as u16;

        let mut rt = runtime_with_program(&words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, 0x1234, "D1 set before Supervisor should survive it");
    }

    // There used to be a test here for "a Supervisor routine that never
    // returns is a clean error, not a hang" -- it relied on the old
    // private-step-loop implementation's own step budget, which doesn't
    // exist anymore (issue #192's whole point is that a Supervisor
    // routine now runs through the *ordinary* dispatch loop, the same one
    // that drives every other guest instruction). An infinite loop inside
    // a Supervisor routine now hangs exactly the same way an infinite
    // loop anywhere else in a guest program already does -- this was
    // never a general infinite-loop guarantee this runtime provides, only
    // a side effect of the old implementation's own private budget, and
    // losing it is the necessary, intentional cost of letting the
    // routine make real library calls through the real dispatch loop.

    #[test]
    fn supervisor_routine_can_make_a_nested_library_call() {
        // The regression this migration (issue #192) fixes: a real
        // ixemul-linked program's exit cleanup calls Supervisor() to
        // restore a bus-error vector, and something reached from there
        // makes an ordinary library call -- which the old step-loop
        // implementation could not route through dispatch and reported
        // as "calling back into another library call from a Supervisor
        // routine isn't supported". Here the routine calls RawMayGetChar
        // (an ordinary, already-registered exec.library LVO) and proves
        // it really ran by negating its documented D0 result (-1) into 1
        // before returning via RTE -- a value only reachable if the
        // nested call actually dispatched and returned.
        let mut words = movea_exec_base_to_a6().to_vec();
        let routine_idx = words.len();
        words.push(move_imm_to_a(5)); // A5 = routine (patched)
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-30)); // Supervisor(a6)
        words.push(RTS);

        // jsr RawMayGetChar(a6) ; neg.l d0 ; rte
        let mut routine = jsr_disp16_a6(-510).to_vec();
        routine.push(0x4480); // neg.l d0
        routine.push(0x4E73); // rte
        let routine_idx_words = words.len();
        words.extend_from_slice(&routine);
        let routine_addr = TRAP_TABLE_END + (routine_idx_words as u32) * 2;
        words[routine_idx + 1] = (routine_addr >> 16) as u16;
        words[routine_idx + 2] = routine_addr as u16;

        let mut rt = runtime_with_program(&words);
        let mut out = Vec::new();
        let code = rt
            .run(&mut out, None)
            .expect("a nested library call from inside a Supervisor routine should now succeed");
        assert_eq!(
            code, 1,
            "RawMayGetChar's documented D0=-1 result, negated, proves the nested call really ran"
        );
    }

    /// `moveq #42,d0 ; rte` through `Supervisor`, on `cpu`: the exit code.
    fn run_supervisor_moveq_42(cpu: M68kCpu) -> i32 {
        let mut words = movea_exec_base_to_a6().to_vec();
        let routine_idx = words.len();
        words.push(move_imm_to_a(5)); // A5 = routine (patched)
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-30)); // Supervisor(a6)
        words.push(RTS);
        let routine_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        words.extend_from_slice(&[0x702A, 0x4E73]); // moveq #42,d0 ; rte
        words[routine_idx + 1] = (routine_addr >> 16) as u16;
        words[routine_idx + 2] = routine_addr as u16;
        let mut rt = runtime_with_program_on(&words, cpu);
        let mut out = Vec::new();
        rt.run(&mut out, None).expect("run should succeed")
    }

    #[test]
    fn supervisor_pushes_the_frame_a_68020_rte_pops() {
        // A 68010 or later RTE reads a format word after the PC, which
        // the 68000's 6-byte frame does not have.
        assert_eq!(run_supervisor_moveq_42(M68kCpu::new()), 42);
        for cpu_type in [
            m68k::CpuType::M68010,
            m68k::CpuType::M68020,
            m68k::CpuType::M68040,
        ] {
            assert_eq!(
                run_supervisor_moveq_42(M68kCpu::with_config(cpu_type, false)),
                42,
                "{cpu_type:?}"
            );
        }
    }

    /// A routine that rewrites its frame's `PC` and `RTE`s there instead
    /// of back to the caller -- what `ixemul.library`'s `longjmp()` does
    /// -- then a second `Supervisor` call from the new place, which must
    /// not be confused by the first never returning.
    fn run_supervisor_rte_elsewhere(cpu: M68kCpu) -> i32 {
        let mut words = movea_exec_base_to_a6().to_vec();
        let routine_idx = words.len();
        words.push(move_imm_to_a(5)); // A5 = routine (patched)
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-30)); // Supervisor(a6)
        words.push(0x7001); // moveq #1,d0 -- not reached
        words.push(RTS);

        // routine: move.l #target,2(sp) ; rte
        let routine_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        let target_patch = words.len() + 1;
        words.extend_from_slice(&[0x2F7C, 0, 0, 0x0002, 0x4E73]);

        // target: a second Supervisor call, whose routine returns 9
        let target_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        let routine2_idx = words.len();
        words.push(move_imm_to_a(5)); // A5 = routine2 (patched)
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-30)); // Supervisor(a6)
        words.push(RTS);
        let routine2_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        words.extend_from_slice(&[0x7009, 0x4E73]); // moveq #9,d0 ; rte

        words[routine_idx + 1] = (routine_addr >> 16) as u16;
        words[routine_idx + 2] = routine_addr as u16;
        words[target_patch] = (target_addr >> 16) as u16;
        words[target_patch + 1] = target_addr as u16;
        words[routine2_idx + 1] = (routine2_addr >> 16) as u16;
        words[routine2_idx + 2] = routine2_addr as u16;
        let mut rt = runtime_with_program_on(&words, cpu);
        let mut out = Vec::new();
        rt.run(&mut out, None).expect("run should succeed")
    }

    #[test]
    fn supervisor_routine_may_rte_somewhere_else() {
        assert_eq!(run_supervisor_rte_elsewhere(M68kCpu::new()), 9);
        assert_eq!(
            run_supervisor_rte_elsewhere(M68kCpu::with_config(m68k::CpuType::M68020, false)),
            9
        );
    }

    #[test]
    fn supervisor_from_user_mode_runs_the_routine_in_supervisor_mode() {
        // A program starts in user mode, on a stack of its own (issue #422).
        // It calls Supervisor and returns the routine's SR & S: the routine
        // must run in supervisor mode, and its RTE must bring the program
        // back to user mode on the user stack, where the final rts finds its
        // address.
        let mut words = movea_exec_base_to_a6().to_vec();
        let routine_idx = words.len();
        words.push(move_imm_to_a(5)); // A5 = routine (patched)
        words.push(0);
        words.push(0);
        words.extend_from_slice(&jsr_disp16_a6(-30)); // Supervisor(a6)
        words.push(RTS);
        let routine_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        // move.w sr,d0 ; andi.l #$2000,d0 ; rte
        words.extend_from_slice(&[0x40C0, 0x0280, 0x0000, 0x2000, 0x4E73]);
        words[routine_idx + 1] = (routine_addr >> 16) as u16;
        words[routine_idx + 2] = routine_addr as u16;
        let mut rt = runtime_with_program(&words);
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, 0x2000, "the routine ran with the S bit set");
    }

    #[test]
    fn an_absurd_field_width_is_capped_not_overflowed_361() {
        // `%99999999999999999999d` overflowed `width * 10 + digit` (debug
        // panic, release wrap to a huge allocation).
        let mem = FlatMemory::new(0x1000);
        let (out, _) = render_format(&mem, b"%99999999999999999999d", 0);
        assert_eq!(out.len(), MAX_FIELD_WIDTH);
        let (out, _) = render_format(&mem, b"%2000000000d", 0);
        assert_eq!(out.len(), MAX_FIELD_WIDTH);
    }
}
