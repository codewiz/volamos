//! `dos.library` `ExAll`/`ExAllEnd`: the batched directory scanner
//! `readdir()`-style callers use instead of `Examine`/`ExNext`.
//!
//! # Why this matters
//!
//! libnix's `readdir()` (and so most gcc-built programs that scan a
//! directory) is built directly on `ExAll()` -- with only the LVO table
//! entry and no handler, every directory looked empty to those
//! programs. Same motivation as amitools PR
//! <https://github.com/AmigaPorts/amitools/pull/8>, which added the
//! equivalent to vamos.
//!
//! # Call shape
//!
//! `ExAll(lock, buffer, size, type, control)` fills `buffer` with a
//! chain of `struct ExAllData` entries (linked through `ed_Next`, each
//! longword-aligned) for the directory `lock` is on, and returns a
//! "more to come" flag: non-zero means call again with the same
//! arguments, `0` means the scan ended -- successfully if `IoErr()` is
//! [`crate::doslock::ERROR_NO_MORE_ENTRIES`], otherwise with that
//! error. `control` is a `struct ExAllControl` that *must* come from
//! `AllocDosObject(DOS_EXALLCONTROL)` (see [`crate::dosfile`]'s
//! `AllocDosObject`); each call writes `eac_Entries` (how many entries
//! this call produced -- possibly `0` even mid-scan, when a pattern
//! filters everything in range out) and `eac_LastKey` (the resume
//! cookie, `0` before the first call and opaque to the caller after
//! that).
//!
//! `type` selects how much of `struct ExAllData` each entry carries:
//! `ED_NAME` (1) .. `ED_OWNER` (7), each level including all the
//! previous ones' fields ([`ED_DATA_SIZES`]). An out-of-range `type`
//! fails with [`crate::dosargs::ERROR_BAD_NUMBER`], matching the
//! autodoc's "sanity-checked" promise.
//!
//! # Scan state: `eac_LastKey` as an index
//!
//! Real filesystems store a handler-private disk key in `eac_LastKey`;
//! the only contract is that the caller zeroes it before the first
//! call and doesn't touch it between calls. Here it's the index of the
//! next entry to examine in the directory's *sorted* listing
//! ([`crate::doslock::sorted_dir_entries`] -- the same deterministic,
//! `.uaem`-sidecar-filtered listing `Examine`/`ExNext` iterate), which
//! is re-taken on every call rather than cached host-side: continuation
//! needs no registry entry to leak if a scan is abandoned, and the
//! sorted order makes the resumed listing stable. An entry that doesn't
//! fit in `buffer` is *not* consumed -- `eac_LastKey` stays put so the
//! next call re-reads it -- and a buffer too small for even one entry
//! fails with [`crate::dosfile::ERROR_NO_FREE_STORE`] rather than
//! looping forever.
//!
//! # `eac_MatchString` and `eac_MatchFunc`
//!
//! `eac_MatchString`, when non-`NULL`, points to a *tokenized* pattern
//! (the autodoc requires `ParsePatternNoCase`) and filters entries by
//! name, case-insensitively -- decoded with [`crate::dospattern`]'s
//! own `decode_from_mem`/`full_match`, i.e. exactly what
//! `MatchPatternNoCase` would do. A corrupt/undecodable buffer matches
//! nothing (same fail-closed posture as `MatchPattern` itself).
//! Entries a pattern rejects still advance `eac_LastKey` -- they're
//! consumed, just not stored.
//!
//! `eac_MatchFunc`, when non-`NULL`, is a guest `struct Hook` called for
//! each entry that gets past the pattern, after the entry is filled in
//! (NDK 3.2 `dos.library/ExAll`): `BOOL = MatchFunc(hook, data, typeptr)`
//! in `A0`/`A1`/`A2`, `A1` the filled-in `ExAllData` and `A2` a pointer to
//! a longword holding the `ED_*` type (register order checked on real
//! Kickstart 3.1 with a probe hook, and the keep/drop behaviour with
//! `fixtures/exalltest`). A `FALSE` drops the entry, which is
//! consumed as a pattern's rejects are. The answer is `D0`'s low word: a
//! `BOOL` is a `WORD` in the dos/exec types, and a compiler sets only
//! that. (Whether real DOS tests the word or the long is not settled by
//! the autodoc; a hook that returns a clean `0` or `-1` is right either
//! way.) An entry is filled in before the hook sees it, so one too big for
//! the room left in the buffer ends the call before the hook is asked, even
//! if the hook would have dropped it. A hook with no `h_Entry` fails the
//! call (`ERROR_BAD_NUMBER`). A scan abandoned from inside its hook (the
//! guest exits there) leaves its 4-byte scratch block to the heap, as any
//! pending continuation is left.
//!
//! The call is made as the handler's own guest-code call, not by stepping
//! the CPU: the scan ([`Scan`]) is held by value in a
//! [`crate::dispatch::ContinuationStack`] closure, the hook is entered
//! through [`crate::dispatch::ContinuationStack::trampoline`], and the
//! closure takes the verdict and carries on with the next entry (or
//! finishes the call), so a hook may make library calls of its own. `A2`
//! and `A6` are given back as the caller had them. The scratch longword
//! for the type is a 4-byte guest allocation freed with the call. The
//! hook works the same for a host directory and a volume in a disk
//! image, as both are a [`Listing`]. [`DosState::ex_all`], which has no
//! CPU, runs the scan without it.
//!
//! # Entry contents
//!
//! Entries are built directly from the host listing plus each entry's
//! `.uaem` sidecar ([`crate::dosmeta`]) for protection/date/comment --
//! no scratch `FileInfoBlock` round trip -- with the same values
//! `Examine`/`ExNext` would report ([`crate::doslock`]'s `fill_fib`
//! defaults: sidecar values if present, else protection `0`, the
//! AmigaOS epoch, empty comment). `ed_OwnerUID`/`ed_OwnerGID` are
//! `0` for a host file, as `fill_fib` reports them, and the stored owner
//! for one on a disk-image volume ([`crate::dosowner`]).
//!
//! `ExAllEnd` terminates a scan early. With the scan state living
//! entirely in `eac_LastKey` there's nothing host-side to free, so it
//! just resets `eac_Entries`/`eac_LastKey` to `0`, leaving the control
//! block ready for a fresh scan -- same observable behavior as vamos's
//! implementation.

use crate::cpu::{AddressRegister, Cpu, DataRegister};
use crate::dispatch::{DOS_LIBRARY_BASE, DispatchError, HandlerContext, LibraryTable};
use crate::dosargs::ERROR_BAD_NUMBER;
use crate::dosfile::{
    DosState, ERROR_INVALID_LOCK, ERROR_NO_FREE_STORE, ERROR_OBJECT_WRONG_TYPE, map_io_error,
};
use crate::doslock::{ENTRY_TYPE_DIR, ENTRY_TYPE_FILE, ERROR_NO_MORE_ENTRIES, merged_dir_entries};
use crate::dosmeta;
use crate::dospattern;
use crate::guestmem::{addr_from_bptr, write_c_string};
use crate::lvos::dos::DOS_LVOS;
use crate::memory::AddressSpace;

// --- AmigaOS constants this module owns (dos/exall.h) ---

/// `ExAll`'s `type` argument: entries carry `ed_Name` only.
pub const ED_NAME: u32 = 1;
/// ... plus `ed_Type`.
pub const ED_TYPE: u32 = 2;
/// ... plus `ed_Size`.
pub const ED_SIZE: u32 = 3;
/// ... plus `ed_Prot`.
pub const ED_PROTECTION: u32 = 4;
/// ... plus `ed_Days`/`ed_Mins`/`ed_Ticks`.
pub const ED_DATE: u32 = 5;
/// ... plus `ed_Comment`.
pub const ED_COMMENT: u32 = 6;
/// ... plus `ed_OwnerUID`/`ed_OwnerGID`.
pub const ED_OWNER: u32 = 7;

/// Bytes of `struct ExAllData` a given `type` stores per entry (index
/// = the `ED_*` value; `ed_Next`+`ed_Name` = 8, each further level
/// adding its own fields' sizes, with `ed_OwnerUID`/`ed_OwnerGID` two
/// `UWORD`s in one longword). The entry's name (and comment, from
/// [`ED_COMMENT`] up) strings follow this fixed part.
const ED_DATA_SIZES: [u32; 8] = [0, 8, 12, 16, 20, 32, 36, 40];

// struct ExAllData field offsets.
const ED_NEXT_OFFSET: u32 = 0;
const ED_NAME_OFFSET: u32 = 4;
const ED_TYPE_OFFSET: u32 = 8;
const ED_SIZE_OFFSET: u32 = 12;
const ED_PROT_OFFSET: u32 = 16;
const ED_DAYS_OFFSET: u32 = 20;
const ED_MINS_OFFSET: u32 = 24;
const ED_TICKS_OFFSET: u32 = 28;
const ED_COMMENT_OFFSET: u32 = 32;
const ED_OWNERUID_OFFSET: u32 = 36;
const ED_OWNERGID_OFFSET: u32 = 38;

// struct ExAllControl field offsets.
const EAC_ENTRIES_OFFSET: u32 = 0;
const EAC_LASTKEY_OFFSET: u32 = 4;
const EAC_MATCHSTRING_OFFSET: u32 = 8;
const EAC_MATCHFUNC_OFFSET: u32 = 12;
/// `sizeof(struct ExAllControl)`: the four longword fields above. Used
/// by [`crate::dosfile`]'s `AllocDosObject(DOS_EXALLCONTROL)`.
pub(crate) const EXALLCONTROL_SIZE: u32 = 16;

/// AmigaOS `BOOL` true/false, same convention as [`crate::doslock`].
const DOSTRUE: u32 = 0xFFFF_FFFF;
const DOSFALSE: u32 = 0;

/// What `ExAll` reports of one entry.
struct EntryInfo {
    is_dir: bool,
    size: u32,
    protection: u32,
    date: (u32, u32, u32),
    comment: Vec<u8>,
    /// The user id over the group id.
    owner: u32,
}

/// The entries of the directory being scanned, in the order `eac_LastKey`
/// indexes them.
enum Listing {
    /// A host directory: sorted names, each entry's data read from the
    /// host (and its `.uaem` sidecar) when it is reached.
    Host {
        entries: Vec<(String, std::path::PathBuf)>,
        /// For each entry, whether its `.uaem` sidecar is kept
        /// ([`crate::vfs::Vfs::sidecars_enabled`]).
        sidecars: Vec<bool>,
    },
    /// A directory on a volume held in a disk image, with every entry's
    /// data from the filesystem.
    Device(Vec<crate::dosdev::DevEntry>),
}

impl Listing {
    fn len(&self) -> usize {
        match self {
            Listing::Host { entries, .. } => entries.len(),
            Listing::Device(entries) => entries.len(),
        }
    }

    /// The entry's name as the guest is given it.
    fn name_bytes(&self, index: usize) -> Vec<u8> {
        match self {
            Listing::Host { entries, .. } => entries[index].0.as_bytes().to_vec(),
            Listing::Device(entries) => crate::dosdev::latin1_bytes(&entries[index].name),
        }
    }

    fn info(&self, index: usize) -> Result<EntryInfo, i32> {
        match self {
            Listing::Host { entries, sidecars } => {
                let entry_path = entries[index].1.clone();
                let meta = std::fs::metadata(&entry_path).map_err(|e| map_io_error(&e))?;
                // ED_DATE comes from this, so the host mtime has to be the
                // fallback or an ExAll scan reports 01-Jan-78 for every
                // entry while ExNext on the same directory shows real dates
                // (issue #287; the inconsistency was found in review).
                let sidecar = dosmeta::read_or_host_date(&entry_path, sidecars[index]);
                let is_dir = meta.is_dir();
                Ok(EntryInfo {
                    is_dir,
                    size: if is_dir {
                        0
                    } else {
                        crate::doslock::fib_size(meta.len())
                    },
                    protection: sidecar.prot,
                    date: (
                        sidecar.date.0 as u32,
                        sidecar.date.1 as u32,
                        sidecar.date.2 as u32,
                    ),
                    comment: sidecar.comment.unwrap_or_default(),
                    // Nowhere to keep one: see crate::dosowner.
                    owner: 0,
                })
            }
            Listing::Device(entries) => {
                let e = &entries[index];
                Ok(EntryInfo {
                    is_dir: e.is_dir,
                    size: if e.is_dir { 0 } else { e.size },
                    protection: e.protection,
                    date: e.date,
                    comment: e.comment.clone(),
                    owner: e.owner,
                })
            }
        }
    }
}

/// One `ExAll` call in progress: everything the entry loop needs, owned,
/// so that it can be parked in a [`ContinuationStack`](crate::dispatch::
/// ContinuationStack) closure while `eac_MatchFunc` runs as guest code
/// (see the module docs, "`eac_MatchFunc`").
struct Scan {
    listing: Listing,
    /// `eac_MatchString`, decoded: `None` = no pattern, `Some(None)` = one
    /// that would not decode (matches nothing).
    pattern: Option<Option<dospattern::Node>>,
    data_type: u32,
    fixed_size: u32,
    control: u32,
    /// `eac_MatchFunc`, `0` for none.
    hook: u32,
    index: usize,
    entries: u32,
    /// Where the next entry goes; u64 so a hostile buffer/size pair can't
    /// wrap the end bound.
    pos: u64,
    end: u64,
    prev_entry: Option<u32>,
    more: bool,
    /// The entry written at `pos` that the hook has yet to rule on, with
    /// the bytes it takes.
    candidate: Option<(u32, u32)>,
}

/// Where [`Scan::run`] stopped.
enum Step {
    /// The scan ended: `Ok(true)` = more entries to come, `Ok(false)` =
    /// complete, `Err(code)` = a real failure.
    Done(Result<bool, i32>),
    /// The entry at this address is filled in and waits for
    /// `eac_MatchFunc`'s verdict ([`Scan::resume`]).
    AskHook(u32),
}

impl Scan {
    /// Checks the arguments and reads the directory, for a call to
    /// [`Scan::run`]. Zeroes `eac_Entries` first, so every error path
    /// leaves it consistent with "no entries".
    fn begin(
        dos: &mut DosState,
        mem: &mut dyn AddressSpace,
        lock_addr: u32,
        buffer: u32,
        size: u32,
        data_type: u32,
        control: u32,
    ) -> Result<Scan, i32> {
        mem.write_u32(control.wrapping_add(EAC_ENTRIES_OFFSET), 0);

        if !(ED_NAME..=ED_OWNER).contains(&data_type) {
            return Err(ERROR_BAD_NUMBER);
        }
        let entry = dos.locks.get(&lock_addr).ok_or(ERROR_INVALID_LOCK)?;
        let host_path = entry.host_path.clone();
        // A directory on a volume held in a disk image (issue #461) is
        // listed by its filesystem; everything else is a host directory.
        let listing = match dos.dev_list_dir(lock_addr) {
            Some(listed) => Listing::Device(listed?),
            None => {
                if !host_path.is_dir() {
                    return Err(ERROR_OBJECT_WRONG_TYPE);
                }
                let entries = merged_dir_entries(dos, lock_addr, &host_path)?;
                let sidecars = entries.iter().map(|(_, p)| dos.sidecars_on(p)).collect();
                Listing::Host { entries, sidecars }
            }
        };

        let match_ptr = mem.read_u32(control.wrapping_add(EAC_MATCHSTRING_OFFSET));
        let pattern = if match_ptr != 0 {
            // A corrupt/undecodable tokenized buffer decodes to None;
            // full_match against a None pattern below matches nothing
            // (fail closed, like MatchPattern itself).
            let mut addr = match_ptr;
            Some(dospattern::decode_from_mem(mem, &mut addr))
        } else {
            None
        };

        Ok(Scan {
            listing,
            pattern,
            data_type,
            fixed_size: ED_DATA_SIZES[data_type as usize],
            control,
            hook: 0,
            index: mem.read_u32(control.wrapping_add(EAC_LASTKEY_OFFSET)) as usize,
            entries: 0,
            pos: u64::from(buffer),
            end: u64::from(buffer) + u64::from(size),
            prev_entry: None,
            more: false,
            candidate: None,
        })
    }

    /// Has the scan ask `control`'s `eac_MatchFunc`, if it has one.
    fn ask_hook(&mut self, mem: &dyn AddressSpace) {
        self.hook = mem.read_u32(self.control.wrapping_add(EAC_MATCHFUNC_OFFSET));
    }

    /// Fills entries from the listing until the buffer is full, the
    /// listing ends, or (with a hook) an entry needs the hook's verdict.
    fn run(&mut self, mem: &mut dyn AddressSpace) -> Step {
        let data_type = self.data_type;
        let fixed_size = self.fixed_size;
        while self.index < self.listing.len() {
            let name = self.listing.name_bytes(self.index);
            if let Some(node) = &self.pattern {
                let matched = node
                    .as_ref()
                    .is_some_and(|n| dospattern::full_match(n, &name, true));
                if !matched {
                    // Consumed (the resume cookie moves past it), just
                    // not stored.
                    self.index += 1;
                    continue;
                }
            }
            let info = match self.listing.info(self.index) {
                Ok(info) => info,
                Err(code) => return Step::Done(Err(code)),
            };
            let comment = &info.comment[..];

            let mut need = fixed_size + name.len() as u32 + 1;
            if data_type >= ED_COMMENT {
                need += comment.len() as u32 + 1;
            }
            need = (need + 3) & !3; // next entry longword-aligned
            if self.pos + u64::from(need) > self.end {
                if self.entries == 0 {
                    // Not even one entry fits: a real error, and
                    // eac_LastKey stays untouched.
                    return Step::Done(Err(ERROR_NO_FREE_STORE));
                }
                // Doesn't fit this call: leave it un-consumed so the
                // next call re-reads it.
                self.more = true;
                break;
            }

            let ead = self.pos as u32;
            let is_dir = info.is_dir;
            let size_val = info.size;
            let mut str_addr = ead + fixed_size;
            mem.write_u32(ead + ED_NEXT_OFFSET, 0);
            mem.write_u32(ead + ED_NAME_OFFSET, str_addr);
            write_c_string(mem, str_addr, &name);
            str_addr += name.len() as u32 + 1;
            if data_type >= ED_TYPE {
                let entry_type = if is_dir {
                    ENTRY_TYPE_DIR
                } else {
                    ENTRY_TYPE_FILE
                };
                mem.write_u32(ead + ED_TYPE_OFFSET, entry_type as u32);
            }
            if data_type >= ED_SIZE {
                mem.write_u32(ead + ED_SIZE_OFFSET, size_val);
            }
            if data_type >= ED_PROTECTION {
                mem.write_u32(ead + ED_PROT_OFFSET, info.protection);
            }
            if data_type >= ED_DATE {
                mem.write_u32(ead + ED_DAYS_OFFSET, info.date.0);
                mem.write_u32(ead + ED_MINS_OFFSET, info.date.1);
                mem.write_u32(ead + ED_TICKS_OFFSET, info.date.2);
            }
            if data_type >= ED_COMMENT {
                mem.write_u32(ead + ED_COMMENT_OFFSET, str_addr);
                write_c_string(mem, str_addr, comment);
            }
            if data_type >= ED_OWNER {
                mem.write_u16(ead + ED_OWNERUID_OFFSET, (info.owner >> 16) as u16);
                mem.write_u16(ead + ED_OWNERGID_OFFSET, info.owner as u16);
            }
            // The entry is filled in first and then shown to the hook (the
            // autodoc's order); a rejected one is overwritten by the next.
            self.candidate = Some((ead, need));
            if self.hook != 0 {
                // A hook that counts what has been kept reads this.
                mem.write_u32(self.control.wrapping_add(EAC_ENTRIES_OFFSET), self.entries);
                return Step::AskHook(ead);
            }
            self.resume(mem, true);
        }

        mem.write_u32(self.control.wrapping_add(EAC_ENTRIES_OFFSET), self.entries);
        mem.write_u32(
            self.control.wrapping_add(EAC_LASTKEY_OFFSET),
            self.index as u32,
        );
        Step::Done(Ok(self.more))
    }

    /// Takes the hook's verdict on the entry [`Step::AskHook`] named (or
    /// `true` with no hook): keeps it in the chain, or drops it. Either
    /// way the entry is consumed, as a pattern's rejects are.
    fn resume(&mut self, mem: &mut dyn AddressSpace, accepted: bool) {
        if let Some((ead, need)) = self.candidate.take()
            && accepted
        {
            if let Some(prev) = self.prev_entry {
                mem.write_u32(prev + ED_NEXT_OFFSET, ead);
            }
            self.prev_entry = Some(ead);
            self.pos += u64::from(need);
            self.entries += 1;
        }
        self.index += 1;
    }
}

impl DosState {
    /// `ExAll(lock, buffer, size, type, control)`: fills `buffer` with
    /// a chain of `ExAllData` entries starting at the listing index in
    /// `control`'s `eac_LastKey`, writing `eac_Entries`/`eac_LastKey`
    /// back. `Ok(true)` = more entries to come (`D0` = `DOSTRUE`),
    /// `Ok(false)` = the scan completed (`D0` = `0`, `IoErr()` =
    /// [`ERROR_NO_MORE_ENTRIES`] -- set by the handler), `Err(code)` =
    /// a real failure (`eac_Entries` already zeroed). See the module
    /// docs for the full contract.
    ///
    /// This is the scan without `eac_MatchFunc`: it has no CPU to run a
    /// guest hook on, so it keeps every entry the pattern lets through.
    /// The `ExAll` handler runs the same [`Scan`] and asks the hook.
    pub fn ex_all(
        &mut self,
        mem: &mut dyn AddressSpace,
        lock_addr: u32,
        buffer: u32,
        size: u32,
        data_type: u32,
        control: u32,
    ) -> Result<bool, i32> {
        let mut scan = Scan::begin(self, mem, lock_addr, buffer, size, data_type, control)?;
        match scan.run(mem) {
            Step::Done(result) => result,
            // `begin` was told to ask no hook.
            Step::AskHook(_) => Err(ERROR_BAD_NUMBER),
        }
    }

    /// `ExAllEnd(lock, buffer, size, type, control)`: terminates a scan
    /// early. No host-side state exists to free (see the module docs),
    /// so this just resets `eac_Entries`/`eac_LastKey`, leaving the
    /// control block ready for a fresh scan.
    pub fn ex_all_end(&mut self, mem: &mut dyn AddressSpace, control: u32) {
        mem.write_u32(control.wrapping_add(EAC_ENTRIES_OFFSET), 0);
        mem.write_u32(control.wrapping_add(EAC_LASTKEY_OFFSET), 0);
    }
}

// --- LVO handlers ---

/// Offset of `h_Entry` in `struct Hook` (`utility/hooks.h`): after the
/// `MinNode` (`mln_Succ`, `mln_Pred`).
const HOOK_ENTRY_OFFSET: u32 = 8;

/// An `ExAll` call parked while `eac_MatchFunc` runs: the scan, the
/// scratch longword the hook's `A2` points at (`0` until the first hook
/// call), and the registers `ExAll` has to give back unchanged.
struct Parked {
    scan: Scan,
    /// Set once the hook has been entered, so `A2`/`A6` are to be given
    /// back.
    hooked: bool,
    type_addr: u32,
    a2: u32,
    a6: u32,
}

/// `ExAll` (`D1` = `BPTR` lock, `D2` = buffer, `D3` = buffer size,
/// `D4` = `ED_*` type, `D5` = `struct ExAllControl*`). `D0` =
/// non-zero if more entries are coming, `0` when the scan ends --
/// with `IoErr()` = [`ERROR_NO_MORE_ENTRIES`] on normal completion,
/// or the real error code otherwise.
fn ex_all_handler<C: Cpu + 'static>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let lock_addr = addr_from_bptr(ctx.cpu.data_register(DataRegister(1)));
    let buffer = ctx.cpu.data_register(DataRegister(2));
    let size = ctx.cpu.data_register(DataRegister(3));
    let data_type = ctx.cpu.data_register(DataRegister(4));
    let control = ctx.cpu.data_register(DataRegister(5));
    let mut scan = match Scan::begin(
        ctx.dos, ctx.mem, lock_addr, buffer, size, data_type, control,
    ) {
        Ok(scan) => scan,
        Err(code) => {
            deliver(ctx, Err(code));
            return Ok(());
        }
    };
    scan.ask_hook(ctx.mem);
    let parked = Parked {
        scan,
        hooked: false,
        type_addr: 0,
        a2: ctx.cpu.address_register(AddressRegister(2)),
        a6: ctx.cpu.address_register(AddressRegister(6)),
    };
    drive(ctx, parked)
}

/// Runs the scan until it ends, or until an entry needs `eac_MatchFunc`:
/// then the hook is entered as guest code (`A0` = the hook, `A1` = the
/// filled-in `ExAllData`, `A2` = a longword holding the `ED_*` type, as
/// the autodoc has it) and this is called again, through a continuation,
/// when it returns.
fn drive<C: Cpu + 'static>(
    ctx: &mut HandlerContext<'_, C>,
    mut parked: Parked,
) -> Result<(), DispatchError> {
    let ead = match parked.scan.run(ctx.mem) {
        Step::Done(result) => {
            finish(ctx, parked, result);
            return Ok(());
        }
        Step::AskHook(ead) => ead,
    };
    let hook = parked.scan.hook;
    let entry = ctx.mem.read_u32(hook.wrapping_add(HOOK_ENTRY_OFFSET));
    if entry == 0 {
        // A hook with no code can't be called (real DOS would jump to
        // 0): an error, not an unfiltered listing.
        finish(ctx, parked, Err(ERROR_BAD_NUMBER));
        return Ok(());
    }
    if parked.type_addr == 0 {
        match ctx.heap.alloc(ctx.mem, 4) {
            Ok(addr) => parked.type_addr = addr,
            Err(_) => {
                finish(ctx, parked, Err(ERROR_NO_FREE_STORE));
                return Ok(());
            }
        }
    }
    // Written for every call: the longword is the hook's to write to.
    ctx.mem.write_u32(parked.type_addr, parked.scan.data_type);
    parked.hooked = true;
    ctx.cpu.set_address_register(AddressRegister(0), hook);
    ctx.cpu.set_address_register(AddressRegister(1), ead);
    ctx.cpu
        .set_address_register(AddressRegister(2), parked.type_addr);
    ctx.continuations
        .trampoline(ctx.cpu, ctx.mem, entry, move |ctx| {
            // A BOOL is a WORD in dos/exec types, and a compiler sets
            // only `D0.W` for one: the high word isn't the answer.
            let accepted = ctx.cpu.data_register(DataRegister(0)) as u16 != 0;
            parked.scan.resume(ctx.mem, accepted);
            drive(ctx, parked)
        });
    Ok(())
}

/// Ends an `ExAll` call: gives back the registers, frees the hook's
/// scratch longword, and reports the result.
fn finish<C: Cpu>(ctx: &mut HandlerContext<'_, C>, parked: Parked, result: Result<bool, i32>) {
    if parked.type_addr != 0 {
        let _ = ctx.heap.free(parked.type_addr);
    }
    if parked.hooked {
        ctx.cpu.set_address_register(AddressRegister(2), parked.a2);
        ctx.cpu.set_address_register(AddressRegister(6), parked.a6);
    }
    deliver(ctx, result);
}

/// Sets `D0` and `IoErr()` for the result of an `ExAll` call.
fn deliver<C: Cpu>(ctx: &mut HandlerContext<'_, C>, result: Result<bool, i32>) {
    match result {
        Ok(true) => {
            ctx.dos.set_io_err(0);
            ctx.cpu.set_data_register(DataRegister(0), DOSTRUE);
        }
        Ok(false) => {
            ctx.dos.set_io_err(ERROR_NO_MORE_ENTRIES);
            ctx.cpu.set_data_register(DataRegister(0), DOSFALSE);
        }
        Err(code) => {
            ctx.dos.set_io_err(code);
            ctx.cpu.set_data_register(DataRegister(0), DOSFALSE);
        }
    }
}

/// `ExAllEnd` (same registers as `ExAll`; only `D5`'s control block is
/// consulted). No return value (real `ExAllEnd` is `void`).
fn ex_all_end_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let control = ctx.cpu.data_register(DataRegister(5));
    ctx.dos.ex_all_end(ctx.mem, control);
    Ok(())
}

/// Registers `ExAll`/`ExAllEnd` onto [`DOS_LIBRARY_BASE`], looked up by
/// name through [`DOS_LVOS`]. Called from
/// [`crate::dispatch::Runtime::new`] alongside the other `dos.library`
/// registrations; same no-`Vfs`-required posture (fails cleanly with
/// `IoErr()` set) as [`crate::doslock::register_lock_handlers`].
pub fn register_dosexall_handlers<C: Cpu + 'static>(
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
    reg!("ExAll", ex_all_handler::<C>);
    reg!("ExAllEnd", ex_all_end_handler::<C>);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{M68kCpu, TRAP_TABLE_END};
    use crate::dispatch::{Runtime, StartConfig};
    use crate::doslock::SHARED_LOCK;
    use crate::guestmem::{GuestHeap, read_c_string};
    use crate::memory::FlatMemory;
    use crate::vfs::{Vfs, VfsConfig};
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    /// A unique temp directory, cleaned up on drop (same pattern as
    /// `doslock.rs`'s tests).
    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let path = std::env::temp_dir().join(format!("volamos-dosexall-test-{tag}-{pid}-{n}"));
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

    /// Guest addresses the DosState-level tests place things at (all
    /// well clear of the test heap's [0x1000, 0x2000) range).
    const CONTROL_ADDR: u32 = 0x3000;
    const PATTERN_ADDR: u32 = 0x3800;
    const BUFFER_ADDR: u32 = 0x4000;

    /// A `(DosState, heap, mem)` triple with a directory lock on
    /// `amiga_path`, ready for `ex_all` calls.
    fn setup(root: &Path, amiga_path: &str) -> (DosState, GuestHeap, FlatMemory, u32) {
        let mut heap = GuestHeap::new(0x1000, 0x2000);
        let mut mem = FlatMemory::new(0x8000);
        let mut dos = DosState::new(Some(vfs_over(root)));
        let bptr = dos
            .lock(&mut heap, &mut mem, amiga_path, SHARED_LOCK)
            .expect("lock should succeed");
        let addr = addr_from_bptr(bptr);
        (dos, heap, mem, addr)
    }

    /// Reads the `ed_Name` strings off a chain of entries starting at
    /// `ead`, following `ed_Next` until `NULL`.
    fn chain_names(mem: &FlatMemory, mut ead: u32, expected_count: u32) -> Vec<Vec<u8>> {
        let mut names = Vec::new();
        for _ in 0..expected_count {
            assert_ne!(ead, 0, "chain shorter than eac_Entries claims");
            names.push(read_c_string(mem, mem.read_u32(ead + ED_NAME_OFFSET)));
            ead = mem.read_u32(ead + ED_NEXT_OFFSET);
        }
        assert_eq!(ead, 0, "last entry's ed_Next must be NULL");
        names
    }

    #[test]
    fn ed_name_scan_lists_all_entries_sorted_in_one_call() {
        let tmp = TempDir::new("edname");
        fs::write(tmp.path().join("b.txt"), b"abc").unwrap();
        fs::write(tmp.path().join("a.txt"), b"hello").unwrap();
        fs::create_dir(tmp.path().join("sub")).unwrap();
        let (mut dos, _heap, mut mem, lock) = setup(tmp.path(), "SYS:");

        let more = dos
            .ex_all(&mut mem, lock, BUFFER_ADDR, 0x400, ED_NAME, CONTROL_ADDR)
            .expect("ex_all should succeed");
        assert!(!more, "everything fits: the scan is complete");
        assert_eq!(mem.read_u32(CONTROL_ADDR + EAC_ENTRIES_OFFSET), 3);
        assert_eq!(
            chain_names(&mem, BUFFER_ADDR, 3),
            vec![b"a.txt".to_vec(), b"b.txt".to_vec(), b"sub".to_vec()]
        );
    }

    #[test]
    fn ed_date_scan_reports_each_entrys_host_mtime() {
        // Found in review of issue #287's fix: ED_DATE came from
        // Meta::default() without a sidecar, so an ExAll scan -- the
        // normal OS 2.0+ directory idiom -- reported 01-Jan-78 for
        // every entry while ExNext on the same directory showed real
        // dates. Internally inconsistent, and still divergent from
        // vamos.
        let tmp = TempDir::new("eddate");
        fs::write(tmp.path().join("f.txt"), b"hello").unwrap();
        let (mut dos, _heap, mut mem, lock) = setup(tmp.path(), "SYS:");

        let more = dos
            .ex_all(&mut mem, lock, BUFFER_ADDR, 0x400, ED_DATE, CONTROL_ADDR)
            .expect("ex_all should succeed");
        assert!(!more);
        assert_eq!(mem.read_u32(CONTROL_ADDR + EAC_ENTRIES_OFFSET), 1);

        let expected = crate::dosdate::datestamp_for_host_path(&tmp.path().join("f.txt"));
        assert_ne!(expected, (0, 0, 0), "the host file has a real date");
        assert_eq!(
            (
                mem.read_u32(BUFFER_ADDR + ED_DAYS_OFFSET) as i32,
                mem.read_u32(BUFFER_ADDR + ED_MINS_OFFSET) as i32,
                mem.read_u32(BUFFER_ADDR + ED_TICKS_OFFSET) as i32,
            ),
            expected,
            "ExAll must agree with Examine/ExNext about a file's date"
        );
    }

    // --- volumes held in disk images (issue #461) ---

    fn setup_device() -> (DosState, GuestHeap, FlatMemory, u32) {
        setup_device_with(false)
    }

    fn setup_device_with(writable: bool) -> (DosState, GuestHeap, FlatMemory, u32) {
        let tmp = std::env::temp_dir();
        let mut heap = GuestHeap::new(0x1000, 0x2000);
        let mut mem = FlatMemory::new(0x8000);
        let mut dos = DosState::new(Some(vfs_over(&tmp)));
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
        dos.mount_device_volume("DH0", std::rc::Rc::new(std::cell::RefCell::new(vol)))
            .unwrap();
        let bptr = dos
            .lock(&mut heap, &mut mem, "DH0:", SHARED_LOCK)
            .expect("lock should succeed");
        (dos, heap, mem, addr_from_bptr(bptr))
    }

    #[test]
    fn a_device_directory_is_listed_with_its_sizes_protection_and_comments() {
        let (mut dos, _heap, mut mem, lock) = setup_device();
        let more = dos
            .ex_all(&mut mem, lock, BUFFER_ADDR, 0x800, ED_COMMENT, CONTROL_ADDR)
            .expect("ex_all should succeed");
        assert!(!more);
        assert_eq!(mem.read_u32(CONTROL_ADDR + EAC_ENTRIES_OFFSET), 5);
        let mut names = Vec::new();
        let mut ead = BUFFER_ADDR;
        while ead != 0 {
            let name = read_c_string(&mem, mem.read_u32(ead + ED_NAME_OFFSET));
            if name == b"secret.txt" {
                assert_eq!(
                    mem.read_u32(ead + ED_PROT_OFFSET),
                    amiga_ffs::meta::FIBF_ARCHIVE
                );
                assert_eq!(
                    read_c_string(&mem, mem.read_u32(ead + ED_COMMENT_OFFSET)),
                    b"a test comment"
                );
                assert_eq!(mem.read_u32(ead + ED_SIZE_OFFSET), 11);
            }
            if name == b"sub" {
                assert_eq!(mem.read_u32(ead + ED_TYPE_OFFSET) as i32, ENTRY_TYPE_DIR);
                assert_eq!(mem.read_u32(ead + ED_SIZE_OFFSET), 0);
            }
            names.push(name);
            ead = mem.read_u32(ead + ED_NEXT_OFFSET);
        }
        names.sort();
        assert_eq!(
            names,
            vec![
                b"big.dat".to_vec(),
                b"readme.txt".to_vec(),
                b"secret.txt".to_vec(),
                b"sub".to_vec(),
                b"\xE9dit.txt".to_vec(), // Latin-1, as on the disk
            ]
        );
    }

    #[test]
    fn a_device_directory_is_listed_with_the_owners_set_on_it() {
        let (mut dos, _heap, mut mem, lock) = setup_device_with(true);
        dos.dev_set_owner("DH0:readme.txt", 0x0123_4567)
            .unwrap()
            .unwrap();
        dos.ex_all(&mut mem, lock, BUFFER_ADDR, 0x800, ED_OWNER, CONTROL_ADDR)
            .expect("ex_all should succeed");
        let mut owned = Vec::new();
        let mut ead = BUFFER_ADDR;
        while ead != 0 {
            let uid = mem.read_u16(ead + ED_OWNERUID_OFFSET);
            let gid = mem.read_u16(ead + ED_OWNERGID_OFFSET);
            if (uid, gid) != (0, 0) {
                let name = read_c_string(&mem, mem.read_u32(ead + ED_NAME_OFFSET));
                owned.push((name, uid, gid));
            }
            ead = mem.read_u32(ead + ED_NEXT_OFFSET);
        }
        assert_eq!(owned, vec![(b"readme.txt".to_vec(), 0x0123, 0x4567)]);
    }

    #[test]
    fn a_device_scan_continues_across_calls_with_a_small_buffer() {
        let (mut dos, _heap, mut mem, lock) = setup_device();
        let mut seen = 0;
        loop {
            let more = dos
                .ex_all(&mut mem, lock, BUFFER_ADDR, 64, ED_NAME, CONTROL_ADDR)
                .expect("ex_all should succeed");
            seen += mem.read_u32(CONTROL_ADDR + EAC_ENTRIES_OFFSET);
            if !more {
                break;
            }
        }
        assert_eq!(seen, 5, "every entry came out exactly once");
    }

    #[test]
    fn a_file_on_a_device_volume_is_the_wrong_type_for_ex_all() {
        let (mut dos, mut heap, mut mem, _) = setup_device();
        let file = dos
            .lock(&mut heap, &mut mem, "DH0:readme.txt", SHARED_LOCK)
            .unwrap();
        assert_eq!(
            dos.ex_all(
                &mut mem,
                addr_from_bptr(file),
                BUFFER_ADDR,
                0x400,
                ED_NAME,
                CONTROL_ADDR
            ),
            Err(ERROR_OBJECT_WRONG_TYPE)
        );
    }

    #[test]
    fn ed_size_scan_fills_type_and_size() {
        let tmp = TempDir::new("edsize");
        fs::write(tmp.path().join("f.txt"), b"hello").unwrap();
        fs::create_dir(tmp.path().join("sub")).unwrap();
        let (mut dos, _heap, mut mem, lock) = setup(tmp.path(), "SYS:");

        let more = dos
            .ex_all(&mut mem, lock, BUFFER_ADDR, 0x400, ED_SIZE, CONTROL_ADDR)
            .expect("ex_all should succeed");
        assert!(!more);
        // Sorted order: f.txt then sub.
        let file_ead = BUFFER_ADDR;
        assert_eq!(
            read_c_string(&mem, mem.read_u32(file_ead + ED_NAME_OFFSET)),
            b"f.txt"
        );
        assert_eq!(
            mem.read_u32(file_ead + ED_TYPE_OFFSET) as i32,
            ENTRY_TYPE_FILE
        );
        assert_eq!(mem.read_u32(file_ead + ED_SIZE_OFFSET), 5);
        let dir_ead = mem.read_u32(file_ead + ED_NEXT_OFFSET);
        assert_eq!(
            read_c_string(&mem, mem.read_u32(dir_ead + ED_NAME_OFFSET)),
            b"sub"
        );
        assert_eq!(
            mem.read_u32(dir_ead + ED_TYPE_OFFSET) as i32,
            ENTRY_TYPE_DIR
        );
        assert_eq!(mem.read_u32(dir_ead + ED_SIZE_OFFSET), 0);
    }

    #[test]
    fn small_buffer_continues_across_calls_via_eac_lastkey() {
        let tmp = TempDir::new("continue");
        for name in ["a.txt", "b.txt", "c.txt"] {
            fs::write(tmp.path().join(name), b"x").unwrap();
        }
        let (mut dos, _heap, mut mem, lock) = setup(tmp.path(), "SYS:");

        // ED_SIZE fixed part 16 + "a.txt\0" = 22 -> 24 aligned; a
        // 32-byte buffer holds exactly one entry per call.
        let mut calls = 0;
        let mut names = Vec::new();
        loop {
            let more = dos
                .ex_all(&mut mem, lock, BUFFER_ADDR, 32, ED_SIZE, CONTROL_ADDR)
                .expect("ex_all should succeed");
            calls += 1;
            let entries = mem.read_u32(CONTROL_ADDR + EAC_ENTRIES_OFFSET);
            names.extend(chain_names(&mem, BUFFER_ADDR, entries));
            if !more {
                break;
            }
            assert!(calls < 10, "scan must terminate");
        }
        assert!(calls >= 2, "the scan should have needed a continuation");
        assert_eq!(
            names,
            vec![b"a.txt".to_vec(), b"b.txt".to_vec(), b"c.txt".to_vec()]
        );
    }

    #[test]
    fn buffer_too_small_for_one_entry_is_no_free_store() {
        let tmp = TempDir::new("toosmall");
        fs::write(tmp.path().join("a.txt"), b"x").unwrap();
        let (mut dos, _heap, mut mem, lock) = setup(tmp.path(), "SYS:");

        let err = dos
            .ex_all(&mut mem, lock, BUFFER_ADDR, 8, ED_SIZE, CONTROL_ADDR)
            .unwrap_err();
        assert_eq!(err, ERROR_NO_FREE_STORE);
        assert_eq!(mem.read_u32(CONTROL_ADDR + EAC_ENTRIES_OFFSET), 0);
        assert_eq!(
            mem.read_u32(CONTROL_ADDR + EAC_LASTKEY_OFFSET),
            0,
            "the failed entry must stay un-consumed"
        );
    }

    #[test]
    fn out_of_range_type_is_bad_number() {
        let tmp = TempDir::new("badtype");
        let (mut dos, _heap, mut mem, lock) = setup(tmp.path(), "SYS:");
        for bad in [0, ED_OWNER + 1] {
            let err = dos
                .ex_all(&mut mem, lock, BUFFER_ADDR, 0x400, bad, CONTROL_ADDR)
                .unwrap_err();
            assert_eq!(err, ERROR_BAD_NUMBER);
        }
    }

    #[test]
    fn file_lock_is_object_wrong_type() {
        let tmp = TempDir::new("filelock");
        fs::write(tmp.path().join("f.txt"), b"x").unwrap();
        let (mut dos, _heap, mut mem, lock) = setup(tmp.path(), "SYS:f.txt");
        let err = dos
            .ex_all(&mut mem, lock, BUFFER_ADDR, 0x400, ED_NAME, CONTROL_ADDR)
            .unwrap_err();
        assert_eq!(err, ERROR_OBJECT_WRONG_TYPE);
    }

    #[test]
    fn unknown_lock_is_invalid_lock() {
        let tmp = TempDir::new("nolock");
        let (mut dos, _heap, mut mem, _lock) = setup(tmp.path(), "SYS:");
        let err = dos
            .ex_all(&mut mem, 0xDEAD, BUFFER_ADDR, 0x400, ED_NAME, CONTROL_ADDR)
            .unwrap_err();
        assert_eq!(err, ERROR_INVALID_LOCK);
    }

    #[test]
    fn eac_match_string_filters_names_case_insensitively() {
        let tmp = TempDir::new("matchstring");
        fs::write(tmp.path().join("a.txt"), b"x").unwrap();
        fs::write(tmp.path().join("b.doc"), b"x").unwrap();
        fs::write(tmp.path().join("C.TXT"), b"x").unwrap();
        let (mut dos, _heap, mut mem, lock) = setup(tmp.path(), "SYS:");

        // Write a tokenized "#?.txt" where eac_MatchString points, the
        // same encoding ParsePatternNoCase would produce.
        let (node, _) = dospattern::parse(b"#?.txt").expect("parse pattern");
        let mut bytes = Vec::new();
        dospattern::encode(&node, &mut bytes);
        bytes.push(0);
        for (i, &b) in bytes.iter().enumerate() {
            mem.write_u8(PATTERN_ADDR + i as u32, b);
        }
        mem.write_u32(CONTROL_ADDR + EAC_MATCHSTRING_OFFSET, PATTERN_ADDR);

        let more = dos
            .ex_all(&mut mem, lock, BUFFER_ADDR, 0x400, ED_NAME, CONTROL_ADDR)
            .expect("ex_all should succeed");
        assert!(!more);
        let entries = mem.read_u32(CONTROL_ADDR + EAC_ENTRIES_OFFSET);
        assert_eq!(
            chain_names(&mem, BUFFER_ADDR, entries),
            vec![b"C.TXT".to_vec(), b"a.txt".to_vec()],
            "b.doc filtered out; matching is case-insensitive"
        );
    }

    #[test]
    fn ed_comment_reads_protection_date_and_comment_from_the_uaem_sidecar() {
        let tmp = TempDir::new("sidecar");
        fs::write(tmp.path().join("f.txt"), b"hello").unwrap();
        dosmeta::write_sidecar(
            &tmp.path().join("f.txt"),
            &dosmeta::Meta {
                prot: 0x11,
                date: (1000, 720, 50),
                comment: Some(b"a note".to_vec()),
            },
        )
        .unwrap();
        let (mut dos, _heap, mut mem, lock) = setup(tmp.path(), "SYS:");

        let more = dos
            .ex_all(&mut mem, lock, BUFFER_ADDR, 0x400, ED_COMMENT, CONTROL_ADDR)
            .expect("ex_all should succeed");
        assert!(!more);
        let ead = BUFFER_ADDR;
        assert_eq!(mem.read_u32(ead + ED_PROT_OFFSET), 0x11);
        assert_eq!(mem.read_u32(ead + ED_DAYS_OFFSET), 1000);
        assert_eq!(mem.read_u32(ead + ED_MINS_OFFSET), 720);
        assert_eq!(mem.read_u32(ead + ED_TICKS_OFFSET), 50);
        assert_eq!(
            read_c_string(&mem, mem.read_u32(ead + ED_COMMENT_OFFSET)),
            b"a note"
        );
    }

    #[test]
    fn uaem_sidecars_never_appear_as_entries() {
        let tmp = TempDir::new("sidecar-hidden");
        fs::write(tmp.path().join("f.txt"), b"hello").unwrap();
        dosmeta::write_sidecar(
            &tmp.path().join("f.txt"),
            &dosmeta::Meta {
                prot: 0,
                date: (0, 0, 0),
                comment: Some(b"x".to_vec()),
            },
        )
        .unwrap();
        let (mut dos, _heap, mut mem, lock) = setup(tmp.path(), "SYS:");

        dos.ex_all(&mut mem, lock, BUFFER_ADDR, 0x400, ED_NAME, CONTROL_ADDR)
            .expect("ex_all should succeed");
        assert_eq!(mem.read_u32(CONTROL_ADDR + EAC_ENTRIES_OFFSET), 1);
        assert_eq!(chain_names(&mem, BUFFER_ADDR, 1), vec![b"f.txt".to_vec()]);
    }

    #[test]
    fn ex_all_end_resets_the_control_block() {
        let tmp = TempDir::new("exallend");
        for name in ["a.txt", "b.txt"] {
            fs::write(tmp.path().join(name), b"x").unwrap();
        }
        let (mut dos, _heap, mut mem, lock) = setup(tmp.path(), "SYS:");

        // One small-buffer call leaves the scan mid-way ...
        let more = dos
            .ex_all(&mut mem, lock, BUFFER_ADDR, 32, ED_SIZE, CONTROL_ADDR)
            .expect("ex_all should succeed");
        assert!(more);
        assert_ne!(mem.read_u32(CONTROL_ADDR + EAC_LASTKEY_OFFSET), 0);

        // ... ExAllEnd abandons it, ready for a fresh scan.
        dos.ex_all_end(&mut mem, CONTROL_ADDR);
        assert_eq!(mem.read_u32(CONTROL_ADDR + EAC_ENTRIES_OFFSET), 0);
        assert_eq!(mem.read_u32(CONTROL_ADDR + EAC_LASTKEY_OFFSET), 0);
    }

    // --- End-to-end tests through Runtime, mirroring doslock.rs's style ---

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

    #[test]
    fn end_to_end_ex_all_via_alloc_dos_object_and_trap_dispatch() {
        let tmp = TempDir::new("e2e-exall");
        fs::write(tmp.path().join("a.txt"), b"hello").unwrap();
        fs::write(tmp.path().join("b.txt"), b"hi").unwrap();
        let name = b"SYS:\0\0\0\0"; // padded so the buffer after it is aligned

        // Lock("SYS:"), AllocDosObject(DOS_EXALLCONTROL, NULL) for the
        // control block, one big-buffer ExAll (completes in one call),
        // then IoErr() as the exit code: ERROR_NO_MORE_ENTRIES.
        let mut words = Vec::new();
        let name_idx = words.len();
        words.push(move_imm_to_d(1)); // D1 = "SYS:" (patched)
        words.push(0);
        words.push(0);
        push_move_imm_to_d(&mut words, 2, SHARED_LOCK as u32);
        push_jsr(&mut words, 6, -84); // Lock(a6): D0 = BPTR
        words.push(0x2600); // move.l d0,d3 (save the lock)

        words.push(0x7201); // moveq #1,d1 (DOS_EXALLCONTROL)
        words.push(0x7400); // moveq #0,d2 (no tags)
        push_jsr(&mut words, 6, -228); // AllocDosObject(a6): D0 = eac
        words.push(0x2A00); // move.l d0,d5 (D5 = control for ExAll)

        words.push(0x2203); // move.l d3,d1 (D1 = the lock)
        let buf_idx = push_move_imm_to_d(&mut words, 2, 0); // D2 = buffer (patched)
        push_move_imm_to_d(&mut words, 3, 0x100); // D3 = buffer size
        push_move_imm_to_d(&mut words, 4, ED_SIZE); // D4 = type
        push_jsr(&mut words, 6, -432); // ExAll(a6): D0 = 0 (scan done)
        push_jsr(&mut words, 6, -132); // IoErr(a6)
        words.push(RTS);

        let name_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        let buf_addr = name_addr + name.len() as u32;
        patch_imm32(&mut words, name_idx, name_addr);
        patch_imm32(&mut words, buf_idx, buf_addr);

        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, &words);
        for (i, &b) in name.iter().enumerate() {
            mem.write_u8(name_addr + i as u32, b);
        }
        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                load_end: entry + 0x400,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        rt.set_vfs(vfs_over(tmp.path()));
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, ERROR_NO_MORE_ENTRIES, "a completed scan's IoErr()");
        // The buffer really holds the chained entries.
        let mem = rt.memory();
        assert_eq!(
            read_c_string(mem, mem.read_u32(buf_addr + ED_NAME_OFFSET)),
            b"a.txt"
        );
        assert_eq!(mem.read_u32(buf_addr + ED_SIZE_OFFSET), 5);
        let second = mem.read_u32(buf_addr + ED_NEXT_OFFSET);
        assert_ne!(second, 0);
        assert_eq!(
            read_c_string(mem, mem.read_u32(second + ED_NAME_OFFSET)),
            b"b.txt"
        );
        assert_eq!(mem.read_u32(second + ED_NEXT_OFFSET), 0);
    }

    // --- eac_MatchFunc (issue #522) ---

    /// The hook code for the end-to-end test, as m68k words:
    /// `cmpi.l #ED_SIZE,(a2)` / `bne reject` (A2 must point at the type) /
    /// `cmpi.l #5,12(a1)` / `seq d0` / `ext.w d0` / `rts` (keep a
    /// 5-byte file) / `reject: moveq #0,d0` / `rts`.
    const SIZE_5_HOOK: [u16; 12] = [
        0x0C92, 0x0000, 0x0003, 0x660E, 0x0CA9, 0x0000, 0x0005, 0x000C, 0x57C0, 0x4880, 0x4E75,
        0x7000,
    ];

    #[test]
    fn a_guest_hook_decides_which_entries_are_kept_and_its_registers_are_given_back() {
        let tmp = TempDir::new("e2e-hook");
        fs::write(tmp.path().join("a.txt"), b"hello").unwrap();
        fs::write(tmp.path().join("b.txt"), b"hi").unwrap();
        fs::write(tmp.path().join("c.txt"), b"world").unwrap();
        let name = b"SYS:\0\0\0\0";

        let mut words = Vec::new();
        let name_idx = words.len();
        words.push(move_imm_to_d(1));
        words.push(0);
        words.push(0);
        push_move_imm_to_d(&mut words, 2, SHARED_LOCK as u32);
        push_jsr(&mut words, 6, -84); // Lock
        words.push(0x2600); // move.l d0,d3
        words.push(0x7201); // moveq #1,d1 (DOS_EXALLCONTROL)
        words.push(0x7400); // moveq #0,d2
        push_jsr(&mut words, 6, -228); // AllocDosObject
        words.push(0x2A00); // move.l d0,d5 (control)
        words.push(0x2045); // movea.l d5,a0
        let hook_idx = words.len();
        words.extend([0x217C, 0, 0, 0x000C]); // move.l #hook,12(a0): eac_MatchFunc
        words.extend([0x247C, 0, 0x1234]); // movea.l #$1234,a2 (must survive)
        words.push(0x2203); // move.l d3,d1
        let buf_idx = push_move_imm_to_d(&mut words, 2, 0);
        push_move_imm_to_d(&mut words, 3, 0x100);
        push_move_imm_to_d(&mut words, 4, ED_SIZE);
        push_jsr(&mut words, 6, -432); // ExAll
        words.push(0x200A); // move.l a2,d0: the exit code
        words.push(RTS);

        let hook_struct = TRAP_TABLE_END + (words.len() as u32) * 2;
        let code_addr = hook_struct + 20; // h_Entry at +8
        let name_addr = code_addr + 2 * SIZE_5_HOOK.len() as u32 + 2;
        let buf_addr = name_addr + name.len() as u32;
        words[hook_idx + 1] = (hook_struct >> 16) as u16;
        words[hook_idx + 2] = hook_struct as u16;
        patch_imm32(&mut words, name_idx, name_addr);
        patch_imm32(&mut words, buf_idx, buf_addr);

        let mut mem = FlatMemory::new(0x2_0000);
        let entry = TRAP_TABLE_END;
        load_words(&mut mem, entry, &words);
        mem.write_u32(hook_struct + HOOK_ENTRY_OFFSET, code_addr);
        load_words(&mut mem, code_addr, &SIZE_5_HOOK);
        mem.write_u16(code_addr + 2 * SIZE_5_HOOK.len() as u32, RTS);
        for (i, &b) in name.iter().enumerate() {
            mem.write_u8(name_addr + i as u32, b);
        }
        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry,
                load_end: entry + 0x400,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        rt.set_vfs(vfs_over(tmp.path()));
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, 0x1234, "A2 is the caller's again after ExAll");
        let mem = rt.memory();
        let first = buf_addr;
        let second = mem.read_u32(first + ED_NEXT_OFFSET);
        assert_eq!(
            read_c_string(mem, mem.read_u32(first + ED_NAME_OFFSET)),
            b"a.txt"
        );
        assert_ne!(second, 0, "c.txt is kept");
        assert_eq!(
            read_c_string(mem, mem.read_u32(second + ED_NAME_OFFSET)),
            b"c.txt"
        );
        assert_eq!(mem.read_u32(second + ED_NEXT_OFFSET), 0, "b.txt is dropped");
    }

    /// Drives a [`Scan`] as the handler does, with `verdict` for each
    /// entry the hook is asked about; returns the names asked about and
    /// the result.
    fn scan_with_verdicts(
        dos: &mut DosState,
        mem: &mut FlatMemory,
        lock: u32,
        size: u32,
        verdict: impl Fn(&[u8]) -> bool,
    ) -> (Vec<Vec<u8>>, Result<bool, i32>) {
        mem.write_u32(CONTROL_ADDR + EAC_MATCHFUNC_OFFSET, 0xDEAD_0000);
        let mut scan =
            Scan::begin(dos, mem, lock, BUFFER_ADDR, size, ED_NAME, CONTROL_ADDR).expect("begin");
        scan.ask_hook(mem);
        let mut asked = Vec::new();
        loop {
            match scan.run(mem) {
                Step::Done(result) => return (asked, result),
                Step::AskHook(ead) => {
                    let name = read_c_string(mem, mem.read_u32(ead + ED_NAME_OFFSET));
                    let accepted = verdict(&name);
                    asked.push(name);
                    scan.resume(mem, accepted);
                }
            }
        }
    }

    #[test]
    fn a_rejected_entry_is_consumed_and_its_space_is_reused() {
        let tmp = TempDir::new("hook-reject");
        for name in ["a", "b", "c", "d"] {
            fs::write(tmp.path().join(name), b"x").unwrap();
        }
        let (mut dos, _heap, mut mem, lock) = setup(tmp.path(), "SYS:");
        // Two 12-byte entries (8 + name + NUL, to a longword) fit in 24.
        let (asked, result) = scan_with_verdicts(&mut dos, &mut mem, lock, 24, |name| {
            name != b"a" && name != b"c"
        });
        assert_eq!(
            asked,
            [b"a".to_vec(), b"b".to_vec(), b"c".to_vec(), b"d".to_vec()]
        );
        assert_eq!(result, Ok(false), "all four fit: a and c took no space");
        assert_eq!(mem.read_u32(CONTROL_ADDR + EAC_ENTRIES_OFFSET), 2);
        assert_eq!(
            chain_names(&mem, BUFFER_ADDR, 2),
            [b"b".to_vec(), b"d".to_vec()]
        );
    }

    #[test]
    fn a_hook_scan_resumes_where_the_buffer_filled_up() {
        let tmp = TempDir::new("hook-resume");
        for name in ["a", "b", "c"] {
            fs::write(tmp.path().join(name), b"x").unwrap();
        }
        let (mut dos, _heap, mut mem, lock) = setup(tmp.path(), "SYS:");
        // Room for one entry: a is kept, b does not fit and waits.
        let (asked, result) = scan_with_verdicts(&mut dos, &mut mem, lock, 12, |_| true);
        assert_eq!(asked, [b"a".to_vec()]);
        assert_eq!(result, Ok(true));
        assert_eq!(mem.read_u32(CONTROL_ADDR + EAC_LASTKEY_OFFSET), 1);
        // The next call starts at b.
        let (asked, result) = scan_with_verdicts(&mut dos, &mut mem, lock, 12, |_| true);
        assert_eq!(asked, [b"b".to_vec()]);
        assert_eq!(result, Ok(true));
    }

    #[test]
    fn a_hook_is_asked_about_a_device_volumes_entries_too() {
        let (mut dos, _heap, mut mem, lock) = setup_device();
        let (asked, result) = scan_with_verdicts(&mut dos, &mut mem, lock, 0x400, |_| false);
        assert!(!asked.is_empty(), "the device listing has entries");
        assert_eq!(result, Ok(false));
        assert_eq!(mem.read_u32(CONTROL_ADDR + EAC_ENTRIES_OFFSET), 0);
    }
}
