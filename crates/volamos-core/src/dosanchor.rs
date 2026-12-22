//! `dos.library` `MatchFirst`/`MatchNext`/`MatchEnd`: the `AnchorPath`-
//! based directory-tree scanner built on top of `crate::dospattern`'s
//! matching engine. Every real `C:` command that resolves a wildcard
//! filename argument (`List`, `Copy`, `Delete`, `Dir`, `Type`, ...) goes
//! through these three calls, for a plain name as well as for a pattern.
//!
//! What follows was measured on Kickstart 3.1 (r40.68, under Copperline;
//! issue #76), on a host directory mount and on FFS, by a probe that prints
//! every field of the `AnchorPath` after every call.
//!
//! # The chain
//!
//! A scan is a chain of `struct AChain` nodes, from `ap_Base` to `ap_Last`
//! ([`AnchorMatchState::nodes`]). `MatchFirst` splits the pattern into:
//!
//! - a **literal prefix**, everything up to the last separator before the
//!   first component with a wildcard (or before the last component, in a
//!   pattern with none): `PROBE:tree/` in `PROBE:tree/#?`. It is one node,
//!   and there is none for a pattern that starts with the wildcard or is a
//!   bare name.
//! - the **components** after it, one node each. A wildcard may be in any of
//!   them (`#?/file#?`). An empty one between two separators is the parent
//!   directory, as in any AmigaDOS path; an empty last one is the directory
//!   itself, reported with an empty name (`PROBE:`, `one//`). One trailing
//!   `/` after a name is dropped: `tree/` is `tree`.
//!
//! Every component is parsed as a pattern, the directory part too: a name
//! with a wildcard character in it needs `'` in front of that, which goes
//! from the text that is locked and reported (`Foo '(old')/x` is `x` in
//! `Foo (old)`, and `Foo (old)/x` a pattern that does not match it), and one
//! that is not a pattern at all (`a)/x`) is `ERROR_BAD_TEMPLATE`.
//!
//! A name is looked for in the directory `an_Lock` is on and nowhere else, so
//! `MV:lib` is not found when only the second directory of the assign `MV:`
//! has it, though `Lock` finds it. `MV:sub/lib` is: there the prefix is locked.
//!
//! Setting `APF_DODIR` before `MatchNext` adds a node for the object just
//! returned, which lists **everything** in it: the pattern is not applied
//! again (`o#?` with `APF_DODIR` on `one` returns all of `one`). Setting it
//! before `MatchFirst` enters the first node of the chain, so
//! `MatchFirst("PROBE:tree")` lists `PROBE:`. The bit is cleared as it is
//! acted on. `APF_DOWILD` has no effect at all.
//!
//! `an_Lock` is always the lock of the directory that *contains* the object
//! in `ap_Info`, for a plain name too: programs `CurrentDir` to it and then
//! use `fib_FileName`.
//!
//! # What one call returns
//!
//! - The next match of the last node, with `fib_FileName` in the caller's
//!   spelling for a component with no wildcard and as it is on the disk
//!   otherwise. `ap_Buf` is the prefix as the caller typed it (issue #46: no
//!   volume is added to a pattern that had none), then the names.
//! - When the node an `APF_DODIR` made runs out, the directory that is left,
//!   with `APF_DIDDIR` set: `ap_Info` is a copy of the parent node's
//!   `an_Info`. For one entered by `MatchFirst` nothing had been examined, so
//!   that is blank, and the call after it returns the entered object itself.
//!   `APF_DIDDIR` is never cleared: that is the caller's business, and so is
//!   not setting `APF_DODIR` on this return, which enters the same directory
//!   again.
//! - [`ERROR_NO_MORE_ENTRIES`] at the end, with the chain freed and
//!   `ap_Base` and `ap_Last` zero.
//!
//! `APF_DirChanged` is set when a call added a node or left one behind, and
//! cleared otherwise.
//!
//! `ap_Buf` needs more than the text and its NUL: one byte is lost for every
//! node of the chain ([`write_buf`]). When it is too small the match is still
//! filled in, [`ERROR_BUFFER_OVERFLOW`] is returned, and the scan can go on.
//!
//! # Scope
//!
//! - **No hard/soft-link distinction**, as in `Examine`/`ExNext`
//!   (`crate::doslock`). `APF_FollowHLinks` has no effect.
//! - **`ap_BreakBits`/`ap_FoundBreak` (`Ctrl-C` abort mid-scan) is not
//!   implemented**: `ap_FoundBreak` is never written.
//! - A directory is listed when its node is made, sorted by name.
//!
//! # `AnchorPath`/`AChain` layout
//!
//! Unlike `ReadArgs`'s opaque `RDArgs` anchor, real guest code reads
//! `AnchorPath` fields directly (`ap_Info.fib_FileName`, `ap_Flags`,
//! `ap_Current->an_Lock`, optionally `ap_Buf`) per the NDK's own worked
//! example, so this runtime lays out real, byte-accurate `struct
//! AnchorPath`/`struct AChain` (NDK `dos/dosasl.h`) in guest memory --
//! `AnchorPath` is caller-allocated (this runtime never allocates it),
//! `AChain` nodes are allocated on the guest heap.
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

use std::path::{Path, PathBuf};

use crate::cpu::{Cpu, DataRegister};
use crate::dispatch::{DOS_LIBRARY_BASE, DispatchError, HandlerContext, LibraryTable};
use crate::dosfile::{DosState, ERROR_NO_FREE_STORE, ERROR_OBJECT_IN_USE, ERROR_OBJECT_NOT_FOUND};
use crate::doslock::{
    ERROR_NO_MORE_ENTRIES, FIB_FILENAME_MAX_CHARS, FIB_SIZE, SHARED_LOCK, fib_size, fill_fib,
};
use crate::dospattern::{self, Node};
use crate::guestmem::{GuestHeap, addr_from_bptr, bptr_from_addr, read_c_string, write_c_string};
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
const AN_CHILD_OFFSET: u32 = 0;
const AN_PARENT_OFFSET: u32 = 4;
const AN_LOCK_OFFSET: u32 = 8;
const AN_INFO_OFFSET: u32 = 12;
/// `sizeof(struct AChain)` up to (not including) the variable-length
/// `an_String` tail -- this runtime doesn't populate `an_String` (it's
/// documented as internal-only), so nothing is allocated for it.
const ACHAIN_SIZE: u32 = AN_INFO_OFFSET + FIB_SIZE + 1; // an_Flags is 1 byte

/// `fib_FileName` within a `FileInfoBlock`.
const FIB_FILENAME_OFFSET: u32 = 8;

const APF_ITSWILD: u8 = 2;
const APF_DODIR: u8 = 4;
const APF_DIDDIR: u8 = 8;
const APF_NOMEMERR: u8 = 16;
const APF_DIR_CHANGED: u8 = 64;

/// One component of the pattern after the literal prefix.
struct Component {
    /// Without its `'` escapes, if it has no wildcard.
    text: String,
    /// The parsed pattern, for a component with a wildcard.
    pattern: Option<Node>,
}

/// What a chain node goes through.
#[derive(Clone, Copy, PartialEq)]
enum NodeKind {
    /// The literal prefix: its one object is that directory, which leads to
    /// the first component and is only returned if `MatchFirst` entered it.
    Prefix,
    /// Component number `n` of the pattern.
    Component(usize),
    /// Everything in a directory entered by `APF_DODIR`.
    All,
}

/// An object a node has reached: where the node after it goes.
#[derive(Clone)]
struct Object {
    /// Its full Amiga path, with the volume, for [`DosState::lock`].
    path: String,
    /// Its path as `ap_Buf` has it.
    display: String,
}

/// One `struct AChain`.
struct ChainNode {
    kind: NodeKind,
    achain_addr: u32,
    /// The guest address of `an_Lock`.
    lock_addr: u32,
    /// The Amiga path of the directory `an_Lock` is on, ending in `:` or `/`.
    /// From the lock, not the caller's text, so that a scan goes on in the
    /// same place after the caller changes its current directory.
    dir_path: String,
    /// What comes before a name of this directory in `ap_Buf`: the caller's
    /// own text (issue #46), empty for a pattern with no prefix.
    display_prefix: String,
    /// The names a wildcard (or [`NodeKind::All`]) has still to return,
    /// the next one last, each with its host path (empty on a volume in a
    /// disk image).
    names: Vec<(String, PathBuf)>,
    /// Whether the single object of a prefix or literal node has been used.
    done: bool,
    /// Whether `MatchFirst` entered this node, so that a prefix's next object
    /// is the directory itself.
    entered: bool,
    /// The object last reached, which `APF_DODIR` enters.
    current: Object,
}

/// Live `MatchFirst`/`MatchNext` state for one `AnchorPath`, keyed by
/// its guest address in [`DosState::anchor_states`].
pub(crate) struct AnchorMatchState {
    components: Vec<Component>,
    /// Whether the volume keeps Latin-1 names (one in a disk image), rather
    /// than the host's UTF-8.
    latin1: bool,
    /// The chain, `ap_Base` first.
    nodes: Vec<ChainNode>,
}

/// The guest side of a scan, to pass around as one thing.
struct Scan<'a> {
    heap: &'a mut GuestHeap,
    mem: &'a mut dyn AddressSpace,
    dos: &'a mut DosState,
    ap_addr: u32,
}

/// `dir` as something a name can be appended to. An empty one stays empty.
fn with_trailing_sep(dir: &str) -> String {
    if dir.is_empty() || dir.ends_with([':', '/']) {
        dir.to_string()
    } else {
        format!("{dir}/")
    }
}

/// `text` in the encoding of the names of its volume.
fn encode_name(text: &str, latin1: bool) -> Vec<u8> {
    if latin1 {
        crate::dosdev::latin1_bytes(text)
    } else {
        text.as_bytes().to_vec()
    }
}

/// Splits a pattern into its literal prefix and its components (see the
/// module docs). `latin1` is whether it names a volume with Latin-1 names.
fn split_pattern(pattern: &str, latin1: bool) -> Result<(String, Vec<Component>), i32> {
    // One `/` after a name goes; after another separator it means something.
    let pattern = match pattern.strip_suffix('/') {
        Some(rest) if !rest.is_empty() && !rest.ends_with([':', '/']) => rest,
        _ => pattern,
    };
    let volume_len = pattern.rfind(':').map_or(0, |i| i + 1);
    let mut prefix = pattern[..volume_len].to_string();
    let mut components: Vec<Component> = Vec::new();
    let mut texts = pattern[volume_len..].split('/').peekable();
    while let Some(text) = texts.next() {
        let (node, wild) = dospattern::parse(&encode_name(text, latin1))
            .map_err(|_| crate::dosargs::ERROR_BAD_TEMPLATE)?;
        if !wild && components.is_empty() && texts.peek().is_some() {
            prefix.push_str(&dospattern::unescape(text));
            prefix.push('/');
            continue;
        }
        components.push(Component {
            text: dospattern::unescape(text),
            pattern: wild.then_some(node),
        });
    }
    Ok((prefix, components))
}

/// What a scan reports for `code`, the error of a failed `Lock`: that the
/// object is in use, or else that there is none.
fn lock_error(code: i32) -> i32 {
    if code == ERROR_OBJECT_IN_USE {
        code
    } else {
        ERROR_OBJECT_NOT_FOUND
    }
}

fn set_flag_bit(mem: &mut dyn AddressSpace, ap_addr: u32, bit: u8, set: bool) {
    let flags = mem.read_u8(ap_addr + AP_FLAGS_OFFSET);
    mem.write_u8(
        ap_addr + AP_FLAGS_OFFSET,
        if set { flags | bit } else { flags & !bit },
    );
}

/// Writes `text` to `ap_Buf`, if there is one. `ends` is where the text of
/// each node of the chain ends in it, the last being all of it.
///
/// Every node costs a byte on top of its text: with `n` of them the text has
/// to be `n + 1` shorter than `ap_Strlen` to be accepted, and what is stored
/// of a longer one stops `n` bytes short of the end (`PROBE:tree/file4`, of
/// 16 bytes and two nodes, takes an `ap_Strlen` of 19; at 18 it is all there
/// and still [`ERROR_BUFFER_OVERFLOW`]). Measured on Kickstart 3.1 for every
/// length around the ends of the nodes.
fn write_buf(
    mem: &mut dyn AddressSpace,
    ap_addr: u32,
    text: &[u8],
    ends: &[usize],
) -> Result<(), i32> {
    let strlen = mem.read_u16(ap_addr + AP_STRLEN_OFFSET) as usize;
    if strlen == 0 {
        return Ok(());
    }
    let mut stored = 0;
    for (i, &end) in ends.iter().enumerate() {
        let limit = strlen.saturating_sub(i + 1);
        if end > limit {
            stored = stored.max(limit);
            break;
        }
        stored = end;
    }
    write_c_string(mem, ap_addr + AP_BUF_OFFSET, &text[..stored]);
    if text.len() + ends.len() + 1 > strlen {
        Err(ERROR_BUFFER_OVERFLOW)
    } else {
        Ok(())
    }
}

/// The names in the directory `lock_addr` is on that `pattern` matches (all
/// of them for `None`), in reverse order, each with its host path (empty on a
/// volume in a disk image).
fn list_names(
    dos: &DosState,
    lock_addr: u32,
    host_dir: &Path,
    pattern: Option<&Node>,
) -> Result<Vec<(String, PathBuf)>, i32> {
    let matches =
        |name: &[u8]| pattern.is_none_or(|pattern| dospattern::full_match(pattern, name, true));
    let mut names: Vec<(String, PathBuf)> = match dos.dev_list_dir(lock_addr) {
        Some(listed) => listed?
            .into_iter()
            .map(|e| (e.name, PathBuf::new()))
            .filter(|(name, _)| matches(&crate::dosdev::latin1_bytes(name)))
            .collect(),
        // The host's entries, and the runtime's where the host has none.
        None => crate::doslock::merged_dir_entries(dos, lock_addr, host_dir)?
            .into_iter()
            .filter(|(name, _)| matches(name.as_bytes()))
            .collect(),
    };
    names.sort_by(|a, b| b.0.cmp(&a.0));
    Ok(names)
}

impl Scan<'_> {
    fn flag(&self, bit: u8) -> bool {
        self.mem.read_u8(self.ap_addr + AP_FLAGS_OFFSET) & bit != 0
    }

    fn set_flag(&mut self, bit: u8, set: bool) {
        set_flag_bit(self.mem, self.ap_addr, bit, set);
    }

    /// A shared lock on `path`: its guest address.
    fn lock(&mut self, path: &str) -> Result<u32, i32> {
        self.dos
            .lock(self.heap, self.mem, path, SHARED_LOCK)
            .map(addr_from_bptr)
            .map_err(lock_error)
    }

    fn unlock(&mut self, lock_addr: u32) {
        self.dos.unlock(self.heap, lock_addr);
    }

    fn is_dir(&self, lock_addr: u32) -> Result<bool, i32> {
        self.dos
            .dev_lock_is_dir(lock_addr)
            .unwrap_or_else(|| Ok(self.dos.locks[&lock_addr].host_path.is_dir()))
    }

    /// Adds a node of `kind` for the directory `dir` to the chain.
    fn push(
        &mut self,
        state: &mut AnchorMatchState,
        kind: NodeKind,
        dir: &Object,
    ) -> Result<(), i32> {
        let lock_addr = self.lock(&dir.path)?;
        let entry = self.dos.locks[&lock_addr].clone();
        let pattern = match kind {
            NodeKind::Component(i) => state.components[i].pattern.as_ref(),
            _ => None,
        };
        let listed = if kind == NodeKind::All || pattern.is_some() {
            list_names(self.dos, lock_addr, &entry.host_path, pattern)
        } else {
            Ok(Vec::new())
        };
        let names = match listed {
            Ok(names) => names,
            // A file has nothing in it, and a directory further down that
            // cannot be read does not end the scan of the rest.
            Err(code) if state.nodes.len() < 2 && self.is_dir(lock_addr) == Ok(true) => {
                self.unlock(lock_addr);
                return Err(code);
            }
            Err(_) => Vec::new(),
        };
        let Ok(achain_addr) = self.heap.alloc(&mut *self.mem, ACHAIN_SIZE) else {
            self.unlock(lock_addr);
            return Err(ERROR_NO_FREE_STORE);
        };
        for i in 0..ACHAIN_SIZE {
            self.mem.write_u8(achain_addr + i, 0);
        }
        self.mem
            .write_u32(achain_addr + AN_LOCK_OFFSET, bptr_from_addr(lock_addr));
        let parent = state.nodes.last().map_or(0, |n| n.achain_addr);
        self.mem.write_u32(achain_addr + AN_PARENT_OFFSET, parent);
        if parent == 0 {
            self.mem
                .write_u32(self.ap_addr + AP_BASE_OFFSET, achain_addr);
        } else {
            self.mem.write_u32(parent + AN_CHILD_OFFSET, achain_addr);
        }
        self.mem
            .write_u32(self.ap_addr + AP_LAST_OFFSET, achain_addr);
        self.set_flag(APF_DIR_CHANGED, true);
        state.nodes.push(ChainNode {
            kind,
            achain_addr,
            lock_addr,
            dir_path: with_trailing_sep(&entry.amiga_path),
            display_prefix: with_trailing_sep(&dir.display),
            names,
            done: false,
            entered: false,
            current: Object {
                path: entry.amiga_path,
                display: dir.display.clone(),
            },
        });
        Ok(())
    }

    /// Removes the last node of the chain; `false` if it was the only one.
    fn pop(&mut self, state: &mut AnchorMatchState) -> bool {
        let node = state.nodes.pop().expect("a chain in use is not empty");
        self.unlock(node.lock_addr);
        let _ = self.heap.free(node.achain_addr);
        let last = state.nodes.last().map_or(0, |n| n.achain_addr);
        self.mem.write_u32(self.ap_addr + AP_LAST_OFFSET, last);
        if last == 0 {
            self.mem.write_u32(self.ap_addr + AP_BASE_OFFSET, 0);
            return false;
        }
        self.mem.write_u32(last + AN_CHILD_OFFSET, 0);
        self.set_flag(APF_DIR_CHANGED, true);
        true
    }

    fn free_chain(&mut self, state: &mut AnchorMatchState) {
        while !state.nodes.is_empty() {
            self.pop(state);
        }
    }

    /// Locks the object the last node, one for the component `index` with no
    /// wildcard, leads to, and makes it that node's current one.
    fn lock_component(&mut self, state: &mut AnchorMatchState, index: usize) -> Result<u32, i32> {
        let last = index + 1 == state.components.len();
        // Between two separators an empty component is the parent; a last one
        // is the directory itself.
        let name = match state.components[index].text.as_str() {
            "" if !last => "/",
            text => text,
        };
        let node = state.nodes.last().expect("the node of the component");
        let display = format!("{}{name}", node.display_prefix);
        let path = format!("{}{name}", node.dir_path);
        let node_lock = node.lock_addr;
        let object = self.lock(&path)?;
        let entry = self.dos.locks[&object].clone();
        if !matches!(name, "" | "/") && self.in_other_directory(node_lock, object) {
            self.unlock(object);
            return Err(ERROR_OBJECT_NOT_FOUND);
        }
        state.nodes.last_mut().expect("as above").current = Object {
            path: entry.amiga_path,
            display,
        };
        Ok(object)
    }

    /// Whether `object_lock`, got by a path in the directory `dir_lock` is on,
    /// was found in a later directory of an assign instead.
    fn in_other_directory(&self, dir_lock: u32, object_lock: u32) -> bool {
        let dir = &self.dos.locks[&dir_lock];
        let object = &self.dos.locks[&object_lock];
        let volume = dir.amiga_path.split(':').next().unwrap_or_default();
        let targets = self
            .dos
            .vfs
            .as_ref()
            .and_then(|vfs| vfs.assign_target_count(volume));
        if targets.is_none_or(|n| n < 2) {
            return false;
        }
        let on_device = self.dos.is_device_lock(dir_lock);
        if on_device || self.dos.is_device_lock(object_lock) {
            return on_device != self.dos.is_device_lock(object_lock);
        }
        let Some(name) = object.host_path.file_name() else {
            return false;
        };
        dir.host_path.join(name).symlink_metadata().is_err()
            // One the runtime provides there.
            && !crate::doslock::merged_dir_entries(self.dos, dir_lock, &dir.host_path)
                .is_ok_and(|entries| entries.iter().any(|(_, path)| *path == object.host_path))
    }

    /// Returns the last node's current object to the caller, as `name`:
    /// `an_Info`, `ap_Info` and `ap_Buf`. `lock_addr` is a lock on it, or with
    /// `listed`, its host path from a listing, on the directory that has it.
    fn report(
        &mut self,
        state: &AnchorMatchState,
        name: &str,
        lock_addr: u32,
        listed: Option<&Path>,
    ) -> Result<(), i32> {
        let node = state.nodes.last().expect("a chain in use is not empty");
        let fib_addr = node.achain_addr + AN_INFO_OFFSET;
        let entry = listed.map(|_| name);
        // An entry of a volume held in a disk image (issue #461): the
        // filesystem fills the block, not a host file's metadata.
        match self
            .dos
            .dev_anchor_fib(self.mem, lock_addr, entry, fib_addr, name)
        {
            Some(filled) => filled?,
            None => {
                // A link in a listing is an entry of its own; a name leads
                // through it.
                let (host_path, meta) = match listed {
                    Some(path) => (path.to_path_buf(), std::fs::symlink_metadata(path)),
                    None => {
                        let path = self.dos.locks[&lock_addr].host_path.clone();
                        let meta = std::fs::metadata(&path);
                        (path, meta)
                    }
                };
                let is_dir = meta.is_ok_and(|m| m.is_dir());
                let size = if is_dir {
                    0
                } else {
                    std::fs::metadata(&host_path).map_or(0, |m| fib_size(m.len()))
                };
                let sidecars = self.dos.sidecars_on(&host_path);
                fill_fib(self.mem, fib_addr, name, is_dir, size, &host_path, sidecars);
            }
        }
        self.show(state)
    }

    /// Copies the last node's `an_Info` to `ap_Info` and writes `ap_Buf`.
    fn show(&mut self, state: &AnchorMatchState) -> Result<(), i32> {
        let node = state.nodes.last().expect("a chain in use is not empty");
        for i in 0..FIB_SIZE {
            let b = self.mem.read_u8(node.achain_addr + AN_INFO_OFFSET + i);
            self.mem.write_u8(self.ap_addr + AP_INFO_OFFSET + i, b);
        }
        let encode = |text: &str| encode_name(text, state.latin1);
        let text = encode(&node.current.display);
        let mut ends: Vec<usize> = state.nodes[1..]
            .iter()
            .map(|n| encode(&n.display_prefix).len())
            .collect();
        ends.push(text.len());
        write_buf(self.mem, self.ap_addr, &text, &ends)
    }

    /// `MatchFirst`, with the pattern split into `prefix` and
    /// `state.components`.
    fn first(&mut self, state: &mut AnchorMatchState, prefix: &str) -> Result<(), i32> {
        // An empty path is the current directory.
        let dir = Object {
            path: prefix.to_string(),
            display: prefix.to_string(),
        };
        let kind = if prefix.is_empty() {
            NodeKind::Component(0)
        } else {
            NodeKind::Prefix
        };
        if let Err(code) = self.push(state, kind, &dir) {
            self.set_flag(APF_ITSWILD, false);
            self.set_flag(APF_NOMEMERR, true);
            return Err(code);
        }
        if self.flag(APF_DODIR) {
            // The first node is entered before it has been looked at.
            state.nodes[0].entered = true;
            if kind != NodeKind::Prefix && state.components[0].pattern.is_none() {
                let object = self
                    .lock_component(state, 0)
                    .inspect_err(|_| self.set_flag(APF_DODIR, false));
                self.unlock(object?);
                let mut name = state.components[0].text.clone();
                name.truncate(name.floor_char_boundary(FIB_FILENAME_MAX_CHARS));
                write_c_string(
                    self.mem,
                    state.nodes[0].achain_addr + AN_INFO_OFFSET + FIB_FILENAME_OFFSET,
                    &encode_name(&name, state.latin1),
                );
            }
        }
        self.advance(state)
    }

    /// The next thing to return, or [`ERROR_NO_MORE_ENTRIES`] with the chain
    /// gone.
    fn advance(&mut self, state: &mut AnchorMatchState) -> Result<(), i32> {
        if self.flag(APF_DODIR)
            && let Some(node) = state.nodes.last()
        {
            self.set_flag(APF_DODIR, false);
            let dir = node.current.clone();
            self.push(state, NodeKind::All, &dir)?;
        }
        while let Some(node) = state.nodes.last_mut() {
            // Whether what the node has reached is to be returned, rather
            // than searched for the next component.
            let (found, next) = match node.kind {
                NodeKind::Prefix if node.done => (false, 0),
                NodeKind::Prefix => {
                    node.done = true;
                    if node.entered {
                        let lock_addr = node.lock_addr;
                        return self.report(state, "", lock_addr, None);
                    }
                    if self.is_dir(state.nodes[0].lock_addr)? {
                        (true, 0)
                    } else {
                        (false, 0)
                    }
                }
                NodeKind::Component(i) if state.components[i].pattern.is_none() => {
                    if node.done {
                        (false, 0)
                    } else {
                        node.done = true;
                        match self.lock_component(state, i) {
                            Ok(object) if i + 1 == state.components.len() => {
                                let name = state.components[i].text.clone();
                                let reported = self.report(state, &name, object, None);
                                self.unlock(object);
                                return reported;
                            }
                            Ok(object) => {
                                self.unlock(object);
                                (true, i + 1)
                            }
                            // A name that is not there ends a scan for it
                            // alone, and not one that has more places to look.
                            Err(code) if i == 0 => return Err(code),
                            Err(_) => (false, 0),
                        }
                    }
                }
                // Entered by `MatchFirst` before it was read: on FFS nothing
                // is left of it afterwards.
                NodeKind::Component(_) if node.entered => (false, 0),
                NodeKind::Component(_) | NodeKind::All => {
                    if let Some((name, host_path)) = node.names.pop() {
                        node.current = Object {
                            path: format!("{}{name}", node.dir_path),
                            display: format!("{}{name}", node.display_prefix),
                        };
                        let lock_addr = node.lock_addr;
                        match node.kind {
                            NodeKind::Component(i) if i + 1 < state.components.len() => {
                                (true, i + 1)
                            }
                            _ => return self.report(state, &name, lock_addr, Some(&host_path)),
                        }
                    } else {
                        (false, 0)
                    }
                }
            };
            if found {
                let dir = state.nodes.last().expect("as above").current.clone();
                match self.push(state, NodeKind::Component(next), &dir) {
                    Err(ERROR_NO_FREE_STORE) => return Err(ERROR_NO_FREE_STORE),
                    Err(code) if state.nodes.len() < 2 && next == 0 => return Err(code),
                    // Something that cannot be entered has no match in it.
                    _ => continue,
                }
            }
            let left = state.nodes.last().expect("as above").kind;
            if self.pop(state) && left == NodeKind::All {
                self.set_flag(APF_DIDDIR, true);
                return self.show(state);
            }
        }
        Err(ERROR_NO_MORE_ENTRIES)
    }
}

fn match_first(
    heap: &mut GuestHeap,
    mem: &mut dyn AddressSpace,
    dos: &mut DosState,
    pat_bytes: &[u8],
    ap_addr: u32,
) -> Result<(), i32> {
    // An `AnchorPath` used again without `MatchEnd`.
    match_end(heap, mem, dos, ap_addr);
    let pattern = crate::guestmem::guest_name(pat_bytes);
    let latin1 = dos.names_device_volume(&pattern);
    let (prefix, components) = split_pattern(&pattern, latin1)?;
    let wild = components.iter().any(|c| c.pattern.is_some());
    let mut state = AnchorMatchState {
        components,
        latin1,
        nodes: Vec::new(),
    };
    let mut scan = Scan {
        heap,
        mem,
        dos,
        ap_addr,
    };
    scan.set_flag(APF_ITSWILD, wild);
    scan.set_flag(APF_NOMEMERR, false);
    scan.set_flag(APF_DIR_CHANGED, false);
    let result = scan.first(&mut state, &prefix);
    match result {
        // The caller may go on past a small `ap_Buf`.
        Ok(()) | Err(ERROR_BUFFER_OVERFLOW) => {
            dos.anchor_states.insert(ap_addr, state);
        }
        // Not all callers call `MatchEnd` when `MatchFirst` failed.
        Err(_) => scan.free_chain(&mut state),
    }
    result
}

fn match_next(
    heap: &mut GuestHeap,
    mem: &mut dyn AddressSpace,
    dos: &mut DosState,
    ap_addr: u32,
) -> Result<(), i32> {
    let state = dos.anchor_states.remove(&ap_addr);
    let mut scan = Scan {
        heap,
        mem,
        dos,
        ap_addr,
    };
    scan.set_flag(APF_DIR_CHANGED, false);
    let Some(mut state) = state else {
        // The scan ended, or never started.
        return Err(if scan.flag(APF_NOMEMERR) {
            ERROR_NO_FREE_STORE
        } else {
            ERROR_NO_MORE_ENTRIES
        });
    };
    let result = scan.advance(&mut state);
    if !state.nodes.is_empty() {
        dos.anchor_states.insert(ap_addr, state);
    }
    result
}

fn match_end(heap: &mut GuestHeap, mem: &mut dyn AddressSpace, dos: &mut DosState, ap_addr: u32) {
    if let Some(mut state) = dos.anchor_states.remove(&ap_addr) {
        let changed = mem.read_u8(ap_addr + AP_FLAGS_OFFSET) & APF_DIR_CHANGED != 0;
        Scan {
            heap,
            mem: &mut *mem,
            dos,
            ap_addr,
        }
        .free_chain(&mut state);
        set_flag_bit(mem, ap_addr, APF_DIR_CHANGED, changed);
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
        path: std::path::PathBuf,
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
    fn a_name_with_a_prefix_is_a_chain_of_two_nodes_locking_its_directory() {
        let tmp = TempDir::new("nonwild");
        fs::write(tmp.path().join("hello.txt"), b"hi").unwrap();
        let (mut heap, mut mem, mut dos) = setup(tmp.path());
        let ap = alloc_ap(&mut heap, &mut mem, 0);

        match_first(&mut heap, &mut mem, &mut dos, b"SYS:hello.txt", ap).expect("match");
        assert_eq!(fib_name(&mem, ap), b"hello.txt");
        let base = mem.read_u32(ap + AP_BASE_OFFSET);
        let last = mem.read_u32(ap + AP_LAST_OFFSET);
        assert_eq!(mem.read_u32(base + AN_CHILD_OFFSET), last);
        assert_eq!(mem.read_u32(last + AN_PARENT_OFFSET), base);
        assert_eq!(mem.read_u32(last + AN_CHILD_OFFSET), 0);
        assert_eq!(locked_dir(&mem, &dos, ap), "SYS:");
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
        // against real Kickstart 3.1 hardware (issue #46, which
        // reverses issue #14's conclusion that it is volume-relative: that
        // came from a host directory mount, and FFS does this).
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
        // reporting convention differs from Examine()'s.
        let tmp = TempDir::new("root-fib-filename");
        fs::create_dir(tmp.path().join("sub")).unwrap();
        let (mut heap, mut mem, mut dos) = setup(tmp.path());
        let ap = alloc_ap(&mut heap, &mut mem, 64);

        // "SYS:" is a prefix with an empty last component: the volume root
        // itself.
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
        // Workbench 3.1.4 List binary, which sets APF_DODIR itself after
        // MatchFirst, before the next MatchNext.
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
    fn dodir_descends_a_level_and_signals_diddir_on_leaving_it() {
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

        // sub/ has only one entry, so the next call pops back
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

    // --- Measured on Kickstart 3.1 (issue #76) ---
    //
    // Each row below is what a probe printed there, for the same tree:
    // `tree/file4`, `tree/empty/`, `tree/one/file1`, `tree/one/deep/file2`.

    const NDK: bool = true;
    const LEAVE: bool = false;

    fn setup_tree(tag: &str) -> (TempDir, GuestHeap, FlatMemory, DosState) {
        let tmp = TempDir::new(tag);
        fs::create_dir_all(tmp.path().join("tree/one/deep")).unwrap();
        fs::create_dir(tmp.path().join("tree/empty")).unwrap();
        fs::write(tmp.path().join("tree/file4"), b"4444").unwrap();
        fs::write(tmp.path().join("tree/one/file1"), b"1").unwrap();
        fs::write(tmp.path().join("tree/one/deep/file2"), b"22").unwrap();
        let (heap, mem, dos) = setup(tmp.path());
        (tmp, heap, mem, dos)
    }

    /// The path of the directory `ap_Current->an_Lock` is on.
    fn locked_dir(mem: &FlatMemory, dos: &DosState, ap: u32) -> String {
        let last = mem.read_u32(ap + AP_LAST_OFFSET);
        let lock = addr_from_bptr(mem.read_u32(last + AN_LOCK_OFFSET));
        dos.locks[&lock].amiga_path.clone()
    }

    /// Runs a whole scan with `ap_Flags` starting as `first_flags`: a row of
    /// `flags|ap_Buf|an_Lock` per return, then the error that ended it. With
    /// `descend`, a directory that is returned is entered, and `APF_DIDDIR`
    /// cleared, as in the NDK's example; otherwise the flags are left alone.
    fn scan(tag: &str, cwd: &str, pattern: &str, first_flags: u8, descend: bool) -> Vec<String> {
        let (_tmp, mut heap, mut mem, mut dos) = setup_tree(tag);
        if !cwd.is_empty() {
            let lock = dos.lock(&mut heap, &mut mem, cwd, SHARED_LOCK).unwrap();
            dos.current_dir(addr_from_bptr(lock)).unwrap();
        }
        let held = dos.locks.len();
        let ap = alloc_ap(&mut heap, &mut mem, 200);
        mem.write_u8(ap + AP_FLAGS_OFFSET, first_flags);
        let mut rows = Vec::new();
        let mut result = match_first(&mut heap, &mut mem, &mut dos, pattern.as_bytes(), ap);
        while result.is_ok() && rows.len() < 40 {
            let buf = String::from_utf8(read_c_string(&mem, ap + AP_BUF_OFFSET)).unwrap();
            let dir = locked_dir(&mem, &dos, ap);
            rows.push(format!("{}|{buf}|{dir}", flags(&mem, ap)));
            if descend {
                let left = flags(&mem, ap) & APF_DIDDIR != 0;
                let is_dir = mem.read_u32(ap + AP_INFO_OFFSET + 4) as i32 > 0;
                set_flag_bit(&mut mem, ap, APF_DIDDIR, false);
                set_flag_bit(&mut mem, ap, APF_DODIR, is_dir && !left);
            }
            result = match_next(&mut heap, &mut mem, &mut dos, ap);
        }
        rows.push(result.unwrap_err().to_string());
        match_end(&mut heap, &mut mem, &mut dos, ap);
        assert_eq!(dos.locks.len(), held, "no lock is left behind");
        rows
    }

    #[test]
    fn a_descent_lists_everything_and_not_the_pattern_again_76() {
        assert_eq!(
            scan("descend-all", "", "SYS:tree/o#?", 0, NDK),
            [
                "66|SYS:tree/one|SYS:tree",
                "66|SYS:tree/one/deep|SYS:tree/one",
                "66|SYS:tree/one/deep/file2|SYS:tree/one/deep",
                "74|SYS:tree/one/deep|SYS:tree/one",
                "2|SYS:tree/one/file1|SYS:tree/one",
                "74|SYS:tree/one|SYS:tree",
                "232",
            ]
        );
    }

    #[test]
    fn a_wildcard_may_be_in_any_component_76() {
        assert_eq!(
            scan("mid-wild", "", "SYS:tree/#?/#?", 0, LEAVE),
            [
                "66|SYS:tree/one/deep|SYS:tree/one",
                "2|SYS:tree/one/file1|SYS:tree/one",
                "232",
            ]
        );
        assert_eq!(
            scan("wild-then-name", "", "SYS:tr#?/file4", 0, LEAVE),
            ["66|SYS:tree/file4|SYS:tree", "232"]
        );
    }

    #[test]
    fn dodir_at_match_first_enters_the_first_node_of_the_chain_76() {
        // The directory the name is in, not the one it names; then that
        // directory is left, and returned once itself.
        assert_eq!(
            scan("dodir-first", "", "SYS:tree/one", APF_DODIR, LEAVE),
            [
                "64|SYS:tree/empty|SYS:tree",
                "0|SYS:tree/file4|SYS:tree",
                "0|SYS:tree/one|SYS:tree",
                "72|SYS:tree/|SYS:tree",
                "8|SYS:tree/|SYS:tree",
                "232",
            ]
        );
        // With no prefix, the named object is the first node.
        assert_eq!(
            scan("dodir-bare", "SYS:tree", "one", APF_DODIR, LEAVE),
            [
                "64|one/deep|SYS:tree/one",
                "0|one/file1|SYS:tree/one",
                "72|one|SYS:tree",
                "8|one|SYS:tree",
                "232",
            ]
        );
        // A bare wildcard has been read by the time it is left: FFS returns
        // none of its matches.
        assert_eq!(
            scan("dodir-wild", "SYS:tree", "o#?", APF_DODIR, LEAVE).last(),
            Some(&"232".to_string())
        );
    }

    #[test]
    fn dodir_after_leaving_a_directory_enters_it_again_76() {
        let (_tmp, mut heap, mut mem, mut dos) = setup_tree("reenter");
        let ap = alloc_ap(&mut heap, &mut mem, 0);
        match_first(&mut heap, &mut mem, &mut dos, b"SYS:tree/empty", ap).unwrap();
        for _ in 0..3 {
            set_flag_bit(&mut mem, ap, APF_DODIR, true);
            // Entered and left in one call, having nothing in it.
            match_next(&mut heap, &mut mem, &mut dos, ap).unwrap();
            assert_eq!(flags(&mem, ap), APF_DIDDIR | APF_DIR_CHANGED);
            assert_eq!(fib_name(&mem, ap), b"empty");
        }
        match_end(&mut heap, &mut mem, &mut dos, ap);
        assert!(dos.locks.is_empty());
    }

    #[test]
    fn separators_name_directories_as_in_any_path_76() {
        // One trailing `/` is dropped.
        assert_eq!(
            scan("trailing", "", "SYS:tree/", 0, LEAVE),
            ["64|SYS:tree|SYS:", "232"]
        );
        // An empty component is the parent directory.
        assert_eq!(
            scan("double", "", "SYS:tree//tree/file4", 0, LEAVE),
            ["64|SYS:tree//tree/file4|SYS:tree", "232"]
        );
        assert_eq!(
            scan("double-wild", "", "SYS:tr#?//tree", 0, LEAVE),
            ["66|SYS:tree//tree|SYS:", "232"]
        );
        // An empty pattern is the current directory.
        assert_eq!(
            scan("empty", "SYS:tree", "", 0, LEAVE),
            ["64||SYS:tree", "232"]
        );
    }

    #[test]
    fn what_a_failed_scan_reports_76() {
        for (pattern, error) in [
            ("SYS:tree/nothere", "205"),
            ("SYS:nothere/#?", "205"),
            ("SYS:tree/n#?", "232"),
            ("SYS:tree/file4/x", "232"),
            ("SYS:tree/file4/#?", "232"),
        ] {
            assert_eq!(scan("failed", "", pattern, 0, LEAVE), [error], "{pattern}");
        }

        // After a missing prefix there is no chain to go on with.
        let (_tmp, mut heap, mut mem, mut dos) = setup_tree("no-chain");
        let ap = alloc_ap(&mut heap, &mut mem, 0);
        assert_eq!(
            match_first(&mut heap, &mut mem, &mut dos, b"SYS:nothere/#?", ap),
            Err(ERROR_OBJECT_NOT_FOUND)
        );
        assert_eq!(flags(&mem, ap), APF_NOMEMERR);
        assert_eq!(
            match_next(&mut heap, &mut mem, &mut dos, ap),
            Err(ERROR_NO_FREE_STORE)
        );
    }

    #[test]
    fn a_small_ap_buf_loses_a_byte_per_node_and_the_scan_goes_on_76() {
        let (_tmp, mut heap, mut mem, mut dos) = setup_tree("small-buf");
        for (strlen, fits, text) in [
            (1, false, ""),
            (2, false, "S"),
            (8, false, "SYS:tre"),
            (9, false, "SYS:tree"),
            (10, false, "SYS:tree/"),
            (11, false, "SYS:tree/"),
            (12, false, "SYS:tree/f"),
            (16, false, "SYS:tree/file4"),
            (17, true, "SYS:tree/file4"),
        ] {
            let ap = alloc_ap(&mut heap, &mut mem, strlen);
            let result = match_first(&mut heap, &mut mem, &mut dos, b"SYS:tree/file4", ap);
            let expected = if fits {
                Ok(())
            } else {
                Err(ERROR_BUFFER_OVERFLOW)
            };
            assert_eq!(result, expected, "{strlen}");
            assert_eq!(fib_name(&mem, ap), b"file4");
            assert_eq!(
                read_c_string(&mem, ap + AP_BUF_OFFSET),
                text.as_bytes(),
                "{strlen}"
            );
            match_end(&mut heap, &mut mem, &mut dos, ap);
        }

        let ap = alloc_ap(&mut heap, &mut mem, 5);
        let lock = dos
            .lock(&mut heap, &mut mem, "SYS:tree", SHARED_LOCK)
            .unwrap();
        dos.current_dir(addr_from_bptr(lock)).unwrap();
        let first = match_first(&mut heap, &mut mem, &mut dos, b"#?", ap);
        assert_eq!(first, Err(ERROR_BUFFER_OVERFLOW), "empty");
        let second = match_next(&mut heap, &mut mem, &mut dos, ap);
        assert_eq!(second, Err(ERROR_BUFFER_OVERFLOW), "file4");
        match_next(&mut heap, &mut mem, &mut dos, ap).expect("one");
        assert_eq!(read_c_string(&mem, ap + AP_BUF_OFFSET), b"one");
        match_end(&mut heap, &mut mem, &mut dos, ap);
    }

    #[test]
    fn a_scan_keeps_its_place_when_the_caller_changes_directory_76() {
        // `CurrentDir(ap_Current->an_Lock)`, as programs do to open the file.
        let (_tmp, mut heap, mut mem, mut dos) = setup_tree("currentdir");
        let lock = dos
            .lock(&mut heap, &mut mem, "SYS:tree", SHARED_LOCK)
            .unwrap();
        dos.current_dir(addr_from_bptr(lock)).unwrap();
        let ap = alloc_ap(&mut heap, &mut mem, 64);
        match_first(&mut heap, &mut mem, &mut dos, b"one/#?", ap).unwrap();
        assert_eq!(fib_name(&mem, ap), b"deep");
        let last = mem.read_u32(ap + AP_LAST_OFFSET);
        let dir = addr_from_bptr(mem.read_u32(last + AN_LOCK_OFFSET));
        dos.current_dir(dir).unwrap();
        set_flag_bit(&mut mem, ap, APF_DODIR, true);
        match_next(&mut heap, &mut mem, &mut dos, ap).unwrap();
        assert_eq!(read_c_string(&mem, ap + AP_BUF_OFFSET), b"one/deep/file2");
        match_end(&mut heap, &mut mem, &mut dos, ap);
    }

    #[test]
    fn an_entered_name_is_found_again_after_the_caller_changes_directory_76() {
        let (_tmp, mut heap, mut mem, mut dos) = setup_tree("currentdir-entered");
        let lock = dos
            .lock(&mut heap, &mut mem, "SYS:tree", SHARED_LOCK)
            .unwrap();
        dos.current_dir(addr_from_bptr(lock)).unwrap();
        let ap = alloc_ap(&mut heap, &mut mem, 64);
        mem.write_u8(ap + AP_FLAGS_OFFSET, APF_DODIR);
        let mut rows = Vec::new();
        let mut result = match_first(&mut heap, &mut mem, &mut dos, b"one", ap);
        while result.is_ok() {
            rows.push((flags(&mem, ap), read_c_string(&mem, ap + AP_BUF_OFFSET)));
            let inside = dos
                .lock(&mut heap, &mut mem, "SYS:tree/one", SHARED_LOCK)
                .unwrap();
            dos.current_dir(addr_from_bptr(inside)).unwrap();
            result = match_next(&mut heap, &mut mem, &mut dos, ap);
        }
        assert_eq!(result, Err(ERROR_NO_MORE_ENTRIES));
        let expected: [(u8, &[u8]); 4] = [
            (64, b"one/deep"),
            (0, b"one/file1"),
            (72, b"one"),
            (8, b"one"),
        ];
        assert_eq!(rows, expected.map(|(f, b)| (f, b.to_vec())));
    }

    #[test]
    fn a_missing_name_clears_dodir_set_before_match_first_76() {
        let (_tmp, mut heap, mut mem, mut dos) = setup_tree("dodir-missing");
        let ap = alloc_ap(&mut heap, &mut mem, 64);
        mem.write_u8(ap + AP_FLAGS_OFFSET, APF_DODIR);
        assert_eq!(
            match_first(&mut heap, &mut mem, &mut dos, b"nothere", ap),
            Err(ERROR_OBJECT_NOT_FOUND)
        );
        assert_eq!(flags(&mem, ap), APF_DIR_CHANGED);
    }

    #[test]
    fn a_quote_is_removed_from_a_name_with_no_wildcard_76() {
        let tmp = TempDir::new("quoted");
        fs::create_dir(tmp.path().join("Foo (old)")).unwrap();
        fs::write(tmp.path().join("Foo (old)/x"), b"x").unwrap();
        fs::write(tmp.path().join("f'2"), b"2").unwrap();
        fs::create_dir(tmp.path().join("a)")).unwrap();
        fs::write(tmp.path().join("a)/x"), b"x").unwrap();
        let (mut heap, mut mem, mut dos) = setup(tmp.path());
        for (pattern, expected) in [
            ("SYS:Foo '(old')/x", Ok("SYS:Foo (old)/x")),
            ("SYS:Foo '(old')/#?", Ok("SYS:Foo (old)/x")),
            ("SYS:Foo '(old')", Ok("SYS:Foo (old)")),
            ("SYS:Foo (old)/x", Err(ERROR_NO_MORE_ENTRIES)),
            ("SYS:Foo (old)", Err(ERROR_NO_MORE_ENTRIES)),
            // Only a quote before a wildcard character is one.
            ("SYS:f'2", Ok("SYS:f'2")),
            ("SYS:f''2", Ok("SYS:f'2")),
            ("SYS:a')/x", Ok("SYS:a)/x")),
            ("SYS:a)/x", Err(crate::dosargs::ERROR_BAD_TEMPLATE)),
        ] {
            let ap = alloc_ap(&mut heap, &mut mem, 64);
            let found = match_first(&mut heap, &mut mem, &mut dos, pattern.as_bytes(), ap)
                .map(|()| String::from_utf8(read_c_string(&mem, ap + AP_BUF_OFFSET)).unwrap());
            assert_eq!(found, expected.map(str::to_string), "{pattern}");
            match_end(&mut heap, &mut mem, &mut dos, ap);
        }
    }

    #[test]
    fn a_name_is_looked_for_in_the_first_directory_of_an_assign_76() {
        let tmp = TempDir::new("multi-assign");
        fs::create_dir(tmp.path().join("A")).unwrap();
        fs::create_dir_all(tmp.path().join("B/libd")).unwrap();
        fs::write(tmp.path().join("A/z"), b"z").unwrap();
        fs::write(tmp.path().join("B/lib"), b"b").unwrap();
        fs::write(tmp.path().join("B/libd/q"), b"q").unwrap();
        let (mut heap, mut mem, mut dos) = setup(tmp.path());
        dos.vfs
            .as_mut()
            .unwrap()
            .set_assign("MV", vec!["SYS:A".to_string(), "SYS:B".to_string()]);
        for (pattern, expected) in [
            ("MV:z", Ok("MV:z")),
            ("MV:Z", Ok("MV:Z")),
            ("MV:lib", Err(ERROR_OBJECT_NOT_FOUND)),
            ("MV:l#?", Err(ERROR_NO_MORE_ENTRIES)),
            ("MV:libd/q", Ok("MV:libd/q")),
            ("MV:#?", Ok("MV:z")),
        ] {
            let ap = alloc_ap(&mut heap, &mut mem, 64);
            let found = match_first(&mut heap, &mut mem, &mut dos, pattern.as_bytes(), ap)
                .map(|()| String::from_utf8(read_c_string(&mem, ap + AP_BUF_OFFSET)).unwrap());
            assert_eq!(found, expected.map(str::to_string), "{pattern}");
            match_end(&mut heap, &mut mem, &mut dos, ap);
        }
        assert!(dos.locks.is_empty());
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
        // exhausts immediately) then IoErr(a6) should report ERROR_NO_MORE_ENTRIES.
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

        // A scan goes on after ERROR_BUFFER_OVERFLOW (issue #76), so what it
        // holds is freed by MatchEnd.
        let live_before = heap.size_of_live_alloc(ap);
        let small = alloc_ap(&mut heap, &mut mem, 4);
        let err = match_first(&mut heap, &mut mem, &mut dos, b"SYS:a.txt", small).unwrap_err();
        assert_eq!(err, ERROR_BUFFER_OVERFLOW);
        match_end(&mut heap, &mut mem, &mut dos, small);
        assert!(dos.locks.is_empty(), "the lock was released");
        assert!(dos.anchor_states.is_empty());
        assert_eq!(heap.size_of_live_alloc(ap), live_before);
    }
}
