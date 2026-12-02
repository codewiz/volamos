//! `dos.library` shell variables: `SetVar`/`GetVar`/`DeleteVar`/`FindVar`.
//!
//! # Scope: local (`LV_VAR`) variables, plus directory-backed global ones
//!
//! Real AmigaOS shell variables come in two flavors: *local* (per-
//! process, kept in memory, linked off `pr_LocalVars`) and *global*
//! (files under the `ENV:` assign, so they're visible to every process
//! and can be made to survive a reboot via `GVF_SAVE_VAR`/`ENVARC:`).
//! Local, `LV_VAR`-type variables are kept purely in memory (see
//! [`DosState::local_vars`]); global (`GVF_GLOBAL_ONLY`) ones are real
//! files under whatever host directory the guest's `ENV:` assign points
//! at (via [`DosState::vfs`], the same mechanism `Open`/`Lock` already
//! use for every other path) -- one file per variable, named after the
//! variable (case preserved on creation, matched case-insensitively on
//! lookup, same as every other [`crate::vfs::Vfs`] path), containing its
//! raw content. This mirrors real AmigaOS (`ENV:` is *always* just a
//! directory, conventionally `RAM:env`) and vamos's own convention for
//! the same thing. If no `ENV:` assign is configured (no [`Vfs`] at
//! all, or one without an `ENV:` volume/assign registered), global
//! reads/writes/deletes fail cleanly with `ERROR_OBJECT_NOT_FOUND` --
//! the same "this variable doesn't exist" a well-behaved caller already
//! has to handle, not a crash or a hang (there is no requester/GUI
//! layer here to block on, unlike real AmigaOS's "please insert volume"
//! prompt for a *literally unknown* device name).
//!
//! `GetVar` without `GVF_LOCAL_ONLY`/`GVF_GLOBAL_ONLY` searches local
//! first, falling back to global if not found there, matching real
//! `GetVar`'s documented search order. `SetVar`/`DeleteVar` don't
//! search: `GVF_GLOBAL_ONLY` picks the global store, its absence picks
//! local, same as real `SetVar`/`DeleteVar` (`DeleteVar` is implemented
//! as `SetVar(name, NULL, 0, flags)`, matching the real one). No
//! `GVF_SAVE_VAR`/`ENVARC:` mirroring (a `SetVar` requesting it just
//! writes `ENV:` normally) and no `LV_ALIAS` support (`SetVar`'s
//! `flags` low byte selecting `LV_ALIAS` is treated as an unsupported
//! request, not a crash) -- neither has come up in the real binaries
//! this runtime has been tested against yet.
//!
//! A new process starts with a copy of its creator's local variables
//! unless `NP_CopyVars` is FALSE: in-runtime ones via
//! [`crate::dosproc`]'s process state, a `System()`/`Execute()` nested
//! run via [`crate::dosseg::SystemRequest::local_vars`].
//!
//! Each local variable also has a guest `struct LocalVar` (`<dos/var.h>`:
//! a 14-byte `struct Node`, `lv_Flags` at 14, `lv_Value` at 16, `lv_Len` at
//! 20) linked into its process's `pr_LocalVars`, sorted by name ignoring
//! case as AROS's `SetVar` keeps the list: libnix's startup walks that
//! list to build `environ`, and `FindVar` returns the node. `SetVar`,
//! `Runtime::set_local_var` (`--var`, and the variables a `System()` run
//! inherits) and `CreateNewProc`'s copy for `NP_CopyVars` build it; a
//! later `SetVar` rewrites `lv_Value`/`lv_Len` in place, so a pointer a
//! guest kept stays readable, and `DeleteVar` unlinks and frees it.
//! `ln_Name` is the name as the program spelled it when the variable was
//! created, `lv_Value` a `NUL`-terminated copy of the content, `lv_Len`
//! its length without the `NUL`, and `ln_Type` is `LV_VAR`. A variable set
//! while the heap was full has no node until `FindVar` builds it. A task
//! that is not a process has no `pr_LocalVars`, so its nodes are not
//! linked. Only `LV_VAR` can be found: an `LV_ALIAS` lookup fails like any
//! missing variable.
//!
//! Variable names are matched case-insensitively (upper-cased before
//! use as the [`DosState::local_vars`] key, or resolved case-
//! insensitively by [`Vfs`] for a global one), matching the real
//! behavior. `SetVar`'s `size == -1` convention (buffer is a `NUL`-
//! terminated string; the runtime measures it) is implemented; ordinary
//! non-printable/binary variable content and `GetVar`'s `GVF_BINARY_VAR`/
//! `GVF_DONT_NULL_TERM` flags are implemented per the documented
//! semantics (content is truncated at the first `NUL`/newline unless
//! `GVF_BINARY_VAR` is set).

use crate::cpu::{Cpu, DataRegister};
use crate::dispatch::{DOS_LIBRARY_BASE, DispatchError, HandlerContext, LibraryTable};
use crate::dosargs::ERROR_BAD_NUMBER;
use crate::dosfile::{
    DosState, ERROR_NO_FREE_STORE, ERROR_OBJECT_NOT_FOUND, map_io_error, map_vfs_error,
};
use crate::execlist::remove_impl;
use crate::exectask::{NT_PROCESS, PR_LOCALVARS_OFFSET};
use crate::guestmem::{GuestHeap, read_c_string, write_c_string};
use crate::lvos::dos::DOS_LVOS;
use crate::memory::AddressSpace;
use crate::vfs::{ResolveMode, Vfs};
use std::cmp::Ordering;
use std::collections::HashMap;

/// The key a local variable is stored under: names are case-insensitive.
pub(crate) fn local_key(raw_name: &[u8]) -> String {
    String::from_utf8_lossy(raw_name).to_ascii_uppercase()
}

const LV_VAR: u32 = 0;
const LV_ALIAS: u32 = 1;
/// `sizeof(struct LocalVar)`.
const LOCAL_VAR_SIZE: u32 = 24;
const GVF_GLOBAL_ONLY: u32 = 0x0100;
const GVF_LOCAL_ONLY: u32 = 0x0200;
const GVF_BINARY_VAR: u32 = 0x0400;
const GVF_DONT_NULL_TERM: u32 = 0x0800;

/// Reads global variable `name`'s content from `ENV:name` on `vfs`.
fn global_get(vfs: Option<&Vfs>, name: &[u8]) -> Result<Vec<u8>, i32> {
    let vfs = vfs.ok_or(ERROR_OBJECT_NOT_FOUND)?;
    let amiga_path = format!("ENV:{}", crate::guestmem::guest_name(name));
    let resolved = vfs
        .resolve_with_amiga_path(&amiga_path, ResolveMode::MustExist)
        .map_err(|e| map_vfs_error(&e))?;
    std::fs::read(&resolved.host_path).map_err(|e| map_io_error(&e))
}

/// Writes global variable `name`'s content to `ENV:name` on `vfs`,
/// creating or overwriting the file.
fn global_set(vfs: Option<&Vfs>, name: &[u8], content: &[u8]) -> Result<(), i32> {
    let vfs = vfs.ok_or(ERROR_OBJECT_NOT_FOUND)?;
    let amiga_path = format!("ENV:{}", crate::guestmem::guest_name(name));
    let resolved = vfs
        .resolve_with_amiga_path(&amiga_path, ResolveMode::ParentMustExist)
        .map_err(|e| map_vfs_error(&e))?;
    vfs.check_writable(&resolved.host_path)
        .map_err(|e| map_vfs_error(&e))?;
    std::fs::write(&resolved.host_path, content).map_err(|e| map_io_error(&e))
}

/// Deletes global variable `name`'s `ENV:name` file on `vfs`. Real
/// `SetVar(name, NULL, 0, flags)` succeeds silently when the variable
/// doesn't exist (verified against real Kickstart), so a missing file
/// is not an error here.
fn global_delete(vfs: Option<&Vfs>, name: &[u8]) -> Result<(), i32> {
    let vfs = vfs.ok_or(ERROR_OBJECT_NOT_FOUND)?;
    let amiga_path = format!("ENV:{}", crate::guestmem::guest_name(name));
    let resolved = match vfs.resolve_with_amiga_path(&amiga_path, ResolveMode::MustExist) {
        Ok(resolved) => resolved,
        Err(_) => return Ok(()),
    };
    // Only once it exists: deleting a missing variable succeeds silently
    // even on a read-only ENV: (issue #455).
    vfs.check_writable(&resolved.host_path)
        .map_err(|e| map_vfs_error(&e))?;
    match std::fs::remove_file(&resolved.host_path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(map_io_error(&e)),
    }
}

const DOSTRUE: u32 = 0xFFFF_FFFF;
const DOSFALSE: u32 = 0;

/// `SetVar` (`D1` = name, `D2` = buffer (`0` deletes), `D3` = size
/// (`-1` = buffer is a `NUL`-terminated string), `D4` = flags). `D0` =
/// `DOSTRUE`/`DOSFALSE` (+ `IoErr()` set on failure).
fn set_var_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let name_ptr = ctx.cpu.data_register(DataRegister(1));
    let buffer_ptr = ctx.cpu.data_register(DataRegister(2));
    let size = ctx.cpu.data_register(DataRegister(3)) as i32;
    let flags = ctx.cpu.data_register(DataRegister(4));

    let result = set_var(ctx.mem, ctx.dos, name_ptr, buffer_ptr, size, flags);
    if result.is_ok() && flags & GVF_GLOBAL_ONLY == 0 {
        let raw_name = read_c_string(ctx.mem, name_ptr);
        sync_local_var_node(ctx.heap, ctx.mem, ctx.dos, ctx.current_task, &raw_name);
    }
    let value = match result {
        Ok(()) => DOSTRUE,
        Err(code) => {
            ctx.dos.set_io_err(code);
            DOSFALSE
        }
    };
    ctx.cpu.set_data_register(DataRegister(0), value);
    Ok(())
}

fn set_var(
    mem: &dyn AddressSpace,
    dos: &mut DosState,
    name_ptr: u32,
    buffer_ptr: u32,
    size: i32,
    flags: u32,
) -> Result<(), i32> {
    if flags & 0xFF == LV_ALIAS {
        return Err(ERROR_OBJECT_NOT_FOUND);
    }
    let raw_name = read_c_string(mem, name_ptr);
    let global = flags & GVF_GLOBAL_ONLY != 0;

    if buffer_ptr == 0 {
        return if global {
            global_delete(dos.vfs.as_ref(), &raw_name)
        } else {
            let key = local_key(&raw_name);
            dos.local_vars.remove(&key);
            Ok(())
        };
    }

    let content: Vec<u8> = if size == -1 {
        read_c_string(mem, buffer_ptr)
    } else {
        (0..size.max(0) as u32)
            .map(|i| mem.read_u8(buffer_ptr.wrapping_add(i)))
            .collect()
    };

    if global {
        global_set(dos.vfs.as_ref(), &raw_name, &content)
    } else {
        let key = local_key(&raw_name);
        dos.local_vars.insert(key, content);
        Ok(())
    }
}

/// `GetVar` (`D1` = name, `D2` = buffer, `D3` = buffer capacity in
/// bytes (including room for a `NUL`), `D4` = flags). `D0` = bytes
/// copied (excluding any terminator), or `-1` (+ `IoErr()` set).
fn get_var_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let name_ptr = ctx.cpu.data_register(DataRegister(1));
    let buffer_ptr = ctx.cpu.data_register(DataRegister(2));
    let size = ctx.cpu.data_register(DataRegister(3)) as i32;
    let flags = ctx.cpu.data_register(DataRegister(4));

    match get_var(ctx.mem, ctx.dos, name_ptr, buffer_ptr, size, flags) {
        Ok(len) => ctx.cpu.set_data_register(DataRegister(0), len as u32),
        Err(code) => {
            ctx.dos.set_io_err(code);
            ctx.cpu.set_data_register(DataRegister(0), 0xFFFF_FFFF);
        }
    }
    Ok(())
}

fn get_var(
    mem: &mut dyn AddressSpace,
    dos: &mut DosState,
    name_ptr: u32,
    buffer_ptr: u32,
    size: i32,
    flags: u32,
) -> Result<i32, i32> {
    if size <= 0 {
        return Err(ERROR_BAD_NUMBER);
    }

    let raw_name = read_c_string(mem, name_ptr);
    let try_local = flags & GVF_GLOBAL_ONLY == 0;
    let try_global = flags & GVF_LOCAL_ONLY == 0;

    let local_hit = if try_local {
        let key = local_key(&raw_name);
        dos.local_vars.get(&key).cloned()
    } else {
        None
    };
    let content: Vec<u8> = match local_hit {
        Some(v) => v,
        None if try_global => global_get(dos.vfs.as_ref(), &raw_name)?,
        None => return Err(ERROR_OBJECT_NOT_FOUND),
    };

    let binary = flags & GVF_BINARY_VAR != 0;
    let mut content: &[u8] = &content;
    if !binary {
        let cut = content
            .iter()
            .position(|&b| b == 0 || b == b'\n')
            .unwrap_or(content.len());
        content = &content[..cut];
    }

    let null_term = !(binary && flags & GVF_DONT_NULL_TERM != 0);
    let capacity = size as usize;
    let max_content = if null_term {
        capacity.saturating_sub(1)
    } else {
        capacity
    };
    let copy_len = content.len().min(max_content);

    let mut addr = buffer_ptr;
    for &b in &content[..copy_len] {
        mem.write_u8(addr, b);
        addr = addr.wrapping_add(1);
    }
    if null_term {
        mem.write_u8(addr, 0);
    }

    Ok(copy_len as i32)
}

/// `DeleteVar` (`D1` = name, `D2` = flags). `D0` = `DOSTRUE`/`DOSFALSE`
/// (+ `IoErr()` set on failure). Equivalent to `SetVar(name, NULL, 0,
/// flags)`.
fn delete_var_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let name_ptr = ctx.cpu.data_register(DataRegister(1));
    let flags = ctx.cpu.data_register(DataRegister(2));

    let result = set_var(ctx.mem, ctx.dos, name_ptr, 0, 0, flags);
    if result.is_ok() && flags & GVF_GLOBAL_ONLY == 0 {
        let raw_name = read_c_string(ctx.mem, name_ptr);
        sync_local_var_node(ctx.heap, ctx.mem, ctx.dos, ctx.current_task, &raw_name);
    }
    let value = match result {
        Ok(()) => DOSTRUE,
        Err(code) => {
            ctx.dos.set_io_err(code);
            DOSFALSE
        }
    };
    ctx.cpu.set_data_register(DataRegister(0), value);
    Ok(())
}

/// `task`'s `pr_LocalVars`, or `None` if `task` is not a process: a
/// `struct Task` has no `pr_LocalVars`.
pub(crate) fn local_var_list(mem: &dyn AddressSpace, task: u32) -> Option<u32> {
    (mem.read_u8(task + 8) == NT_PROCESS).then_some(task + PR_LOCALVARS_OFFSET)
}

/// Compares the guest string at `addr` with `name` as `Stricmp` does,
/// folded to lower case, without copying either.
fn stricmp_guest(mem: &dyn AddressSpace, addr: u32, name: &[u8]) -> Ordering {
    let mut i = 0;
    loop {
        let a = mem
            .read_u8(addr.wrapping_add(i as u32))
            .to_ascii_lowercase();
        let b = name.get(i).map_or(0, u8::to_ascii_lowercase);
        if a != b || a == 0 {
            return a.cmp(&b);
        }
        i += 1;
    }
}

/// Links `node` into `list` before the first node whose name sorts after
/// `name`, ignoring case as `Stricmp` does (folded to lower case), so the
/// list stays sorted as AROS's `SetVar` keeps `pr_LocalVars`.
fn insert_sorted(mem: &mut dyn AddressSpace, list: u32, node: u32, name: &[u8]) {
    let last = mem.read_u32(list + 8); // mlh_TailPred
    let mut next = if last == list || stricmp_guest(mem, mem.read_u32(last + 10), name).is_le() {
        // Empty, or `name` sorts last, as each name of an inherited
        // environment does (see `spelled_local_vars`): append.
        list + 4 // the tail sentinel
    } else {
        mem.read_u32(list) // mlh_Head
    };
    while mem.read_u32(next) != 0 {
        if stricmp_guest(mem, mem.read_u32(next + 10), name).is_gt() {
            break;
        }
        next = mem.read_u32(next);
    }
    // Before `next`, which may be the list's tail sentinel.
    let pred = mem.read_u32(next + 4);
    mem.write_u32(node, next); // ln_Succ
    mem.write_u32(node + 4, pred); // ln_Pred
    mem.write_u32(pred, node);
    mem.write_u32(next + 4, node);
}

/// Builds the guest `struct LocalVar` of a local variable called `name`,
/// spelled as the program gave it, holding `content`, and links it into
/// `list` (a process's `pr_LocalVars`; `None` leaves it unlinked). Returns
/// the blocks [`DosState::local_var_nodes`] keeps: the node, the name, the
/// value and the value buffer's capacity.
pub(crate) fn link_local_var_node(
    heap: &mut GuestHeap,
    mem: &mut dyn AddressSpace,
    list: Option<u32>,
    name: &[u8],
    content: &[u8],
) -> Result<[u32; 4], i32> {
    let len = content.len() as u32;
    let mut blocks = Vec::with_capacity(3);
    for size in [LOCAL_VAR_SIZE, name.len() as u32 + 1, len + 1] {
        match heap.alloc(mem, size) {
            Ok(addr) => blocks.push(addr),
            Err(_) => {
                for addr in blocks {
                    let _ = heap.free(addr);
                }
                return Err(ERROR_NO_FREE_STORE);
            }
        }
    }
    let (node, name_addr, value) = (blocks[0], blocks[1], blocks[2]);
    write_c_string(mem, name_addr, name);
    for (i, &b) in content.iter().enumerate() {
        mem.write_u8(value + i as u32, b);
    }
    mem.write_u8(value + len, 0);
    for off in 0..LOCAL_VAR_SIZE {
        mem.write_u8(node + off, 0); // ln_Type LV_VAR, lv_Flags 0
    }
    mem.write_u32(node + 10, name_addr); // ln_Name
    mem.write_u32(node + 16, value); // lv_Value
    mem.write_u32(node + 20, len); // lv_Len
    if let Some(list) = list {
        insert_sorted(mem, list, node, name);
    }
    Ok([node, name_addr, value, len + 1])
}

impl DosState {
    /// Each local variable's name as the program spelled it, read from its
    /// node, keyed like [`DosState::local_vars`]. A variable without a node
    /// is missing.
    pub(crate) fn local_var_names(&self, mem: &dyn AddressSpace) -> HashMap<String, Vec<u8>> {
        self.local_var_nodes
            .iter()
            .map(|(key, blocks)| (key.clone(), read_c_string(mem, blocks[1])))
            .collect()
    }
}

/// `vars` as `(name, value)` pairs in `pr_LocalVars` order, each named as
/// in `names`, or by its key when `names` has none.
pub(crate) fn spelled_local_vars(
    vars: &HashMap<String, Vec<u8>>,
    names: &HashMap<String, Vec<u8>>,
) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut keys: Vec<&String> = vars.keys().collect();
    // In pr_LocalVars order, so each name links in at the end of the list.
    keys.sort_by(|a, b| {
        a.bytes()
            .map(|c| c.to_ascii_lowercase())
            .cmp(b.bytes().map(|c| c.to_ascii_lowercase()))
    });
    keys.into_iter()
        .map(|key| {
            let name = names
                .get(key)
                .cloned()
                .unwrap_or_else(|| key.as_bytes().to_vec());
            (name, vars[key].clone())
        })
        .collect()
}

/// Updates the node of local variable `raw_name` in `process`'s
/// `pr_LocalVars` after a `SetVar` or `DeleteVar`: creates it for a new
/// variable, unlinks and frees it for a deleted one, and rewrites the
/// value in place for a changed one (in a larger buffer if the old one is
/// too small), so the node address a guest holds stays valid. If the heap
/// is full, the variable has no node until `FindVar` builds it.
pub(crate) fn sync_local_var_node(
    heap: &mut GuestHeap,
    mem: &mut dyn AddressSpace,
    dos: &mut DosState,
    process: u32,
    raw_name: &[u8],
) {
    let key = local_key(raw_name);
    let content = dos.local_vars.get(&key).cloned();
    let Some([node, name, value, cap]) = dos.local_var_nodes.get(&key).copied() else {
        if let Some(content) = content {
            let list = local_var_list(mem, process);
            if let Ok(blocks) = link_local_var_node(heap, mem, list, raw_name, &content) {
                dos.local_var_nodes.insert(key, blocks);
            }
        }
        return;
    };
    let Some(content) = content else {
        dos.local_var_nodes.remove(&key);
        // A plain task's node was never linked.
        if mem.read_u32(node) != 0 {
            remove_impl(mem, node);
        }
        for addr in [node, name, value] {
            let _ = heap.free(addr);
        }
        return;
    };
    let len = content.len() as u32;
    let (value, cap) = if len < cap {
        (value, cap)
    } else if let Ok(bigger) = heap.alloc(mem, len + 1) {
        let _ = heap.free(value);
        (bigger, len + 1)
    } else {
        // No room for the new value: the node keeps the old one rather
        // than pointing at freed memory.
        return;
    };
    for (i, &b) in content.iter().enumerate() {
        mem.write_u8(value + i as u32, b);
    }
    mem.write_u8(value + len, 0);
    mem.write_u32(node + 16, value); // lv_Value
    mem.write_u32(node + 20, len); // lv_Len
    dos.local_var_nodes.insert(key, [node, name, value, cap]);
}

/// `FindVar` (`D1` = name, `D2` = type). `D0` = the `struct LocalVar`, or
/// `NULL` with `IoErr()` = `ERROR_OBJECT_NOT_FOUND` (`ERROR_NO_FREE_STORE`
/// if the heap has no room for the structure). Only the local list is
/// searched, whatever `GVF_*` bits a caller adds to `type`.
fn find_var_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let name_ptr = ctx.cpu.data_register(DataRegister(1));
    let var_type = ctx.cpu.data_register(DataRegister(2)) & 0xFF;

    let process = ctx.current_task;
    let node = match find_var(ctx.heap, ctx.mem, ctx.dos, process, name_ptr, var_type) {
        Ok(node) => node,
        Err(code) => {
            ctx.dos.set_io_err(code);
            0
        }
    };
    ctx.cpu.set_data_register(DataRegister(0), node);
    Ok(())
}

/// The guest `struct LocalVar` of a local `LV_VAR` variable of `process`:
/// the one in its `pr_LocalVars`, or, if the heap was full when the
/// variable was set, one built now.
fn find_var(
    heap: &mut GuestHeap,
    mem: &mut dyn AddressSpace,
    dos: &mut DosState,
    process: u32,
    name_ptr: u32,
    var_type: u32,
) -> Result<u32, i32> {
    if var_type != LV_VAR {
        return Err(ERROR_OBJECT_NOT_FOUND);
    }
    let raw_name = read_c_string(mem, name_ptr);
    let key = local_key(&raw_name);
    if let Some(&[node, ..]) = dos.local_var_nodes.get(&key) {
        return Ok(node);
    }
    let Some(content) = dos.local_vars.get(&key).cloned() else {
        return Err(ERROR_OBJECT_NOT_FOUND);
    };
    let list = local_var_list(mem, process);
    let blocks = link_local_var_node(heap, mem, list, &raw_name, &content)?;
    dos.local_var_nodes.insert(key, blocks);
    Ok(blocks[0])
}

/// Registers `SetVar`/`GetVar`/`DeleteVar` onto [`DOS_LIBRARY_BASE`],
/// looked up by name through [`DOS_LVOS`]. Called from
/// [`crate::dispatch::Runtime::new`] alongside the other `dos.library`
/// registrations.
pub fn register_dosvar_handlers<C: Cpu + 'static>(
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
    reg!("SetVar", set_var_handler::<C>);
    reg!("GetVar", get_var_handler::<C>);
    reg!("DeleteVar", delete_var_handler::<C>);
    reg!("FindVar", find_var_handler::<C>);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::guestmem::write_c_string;
    use crate::memory::FlatMemory;
    use crate::vfs::VfsConfig;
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
            let path = std::env::temp_dir().join(format!("volamos-dosvar-test-{tag}-{pid}-{n}"));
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

    fn setup() -> (FlatMemory, DosState) {
        (FlatMemory::new(0x1000), DosState::new(None))
    }

    #[test]
    fn set_then_get_round_trips() {
        let (mut mem, mut dos) = setup();
        write_c_string(&mut mem, 0x100, b"MYVAR");
        write_c_string(&mut mem, 0x200, b"hello");
        set_var(&mem, &mut dos, 0x100, 0x200, -1, 0).expect("set should succeed");

        let mut buf = [0u8; 32];
        for (i, b) in buf.iter_mut().enumerate() {
            mem.write_u8(0x300 + i as u32, *b);
            *b = 0;
        }
        let len = get_var(&mut mem, &mut dos, 0x100, 0x300, 32, 0).expect("get should succeed");
        assert_eq!(len, 5);
        assert_eq!(read_c_string(&mem, 0x300), b"hello");
    }

    #[test]
    fn name_matching_is_case_insensitive() {
        let (mut mem, mut dos) = setup();
        write_c_string(&mut mem, 0x100, b"MyVar");
        write_c_string(&mut mem, 0x200, b"x");
        set_var(&mem, &mut dos, 0x100, 0x200, -1, 0).expect("set should succeed");

        write_c_string(&mut mem, 0x110, b"myvar");
        let len = get_var(&mut mem, &mut dos, 0x110, 0x300, 8, 0).expect("get should succeed");
        assert_eq!(len, 1);
    }

    #[test]
    fn get_missing_var_is_object_not_found() {
        let (mut mem, mut dos) = setup();
        write_c_string(&mut mem, 0x100, b"NOPE");
        let err = get_var(&mut mem, &mut dos, 0x100, 0x300, 8, 0).unwrap_err();
        assert_eq!(err, ERROR_OBJECT_NOT_FOUND);
    }

    #[test]
    fn get_truncates_at_buffer_capacity() {
        let (mut mem, mut dos) = setup();
        write_c_string(&mut mem, 0x100, b"LONGVAR");
        write_c_string(&mut mem, 0x200, b"0123456789");
        set_var(&mem, &mut dos, 0x100, 0x200, -1, 0).expect("set should succeed");

        let len = get_var(&mut mem, &mut dos, 0x100, 0x300, 4, 0).expect("get should succeed");
        assert_eq!(len, 3, "capacity 4 leaves room for 3 chars + NUL");
        assert_eq!(read_c_string(&mem, 0x300), b"012");
    }

    #[test]
    fn set_null_buffer_deletes() {
        let (mut mem, mut dos) = setup();
        write_c_string(&mut mem, 0x100, b"TEMP");
        write_c_string(&mut mem, 0x200, b"x");
        set_var(&mem, &mut dos, 0x100, 0x200, -1, 0).expect("set should succeed");
        set_var(&mem, &mut dos, 0x100, 0, 0, 0).expect("delete should succeed");
        let err = get_var(&mut mem, &mut dos, 0x100, 0x300, 8, 0).unwrap_err();
        assert_eq!(err, ERROR_OBJECT_NOT_FOUND);
    }

    #[test]
    fn delete_missing_var_succeeds_silently() {
        // Real SetVar(name, NULL, 0, flags) on a variable that doesn't
        // exist succeeds (verified against real Kickstart), it doesn't
        // raise ERROR_OBJECT_NOT_FOUND.
        let (mut mem, mut dos) = setup();
        write_c_string(&mut mem, 0x100, b"NOPE");
        set_var(&mem, &mut dos, 0x100, 0, 0, 0).expect("delete of missing var should succeed");
    }

    #[test]
    fn global_only_without_a_vfs_fails_cleanly() {
        // No Vfs configured at all: same "no ENV: assign to resolve
        // against" reasoning as every other path-based call's
        // established convention -- fails cleanly, not a crash or a
        // hang (see this module's doc comment on why that's correct
        // even though real hardware would show a requester here).
        let (mut mem, mut dos) = setup();
        write_c_string(&mut mem, 0x100, b"X");
        write_c_string(&mut mem, 0x200, b"y");
        let err = set_var(&mem, &mut dos, 0x100, 0x200, -1, GVF_GLOBAL_ONLY).unwrap_err();
        assert_eq!(err, ERROR_OBJECT_NOT_FOUND);
        let err = get_var(&mut mem, &mut dos, 0x100, 0x300, 8, GVF_GLOBAL_ONLY).unwrap_err();
        assert_eq!(err, ERROR_OBJECT_NOT_FOUND);
    }

    /// A `TempDir` + `Vfs` with `ENV:` assigned to a fresh subdirectory,
    /// for the directory-backed global-variable tests below.
    fn setup_with_env() -> (FlatMemory, DosState, TempDir) {
        let tmp = TempDir::new("dosvar-env");
        fs::create_dir(tmp.path().join("env")).unwrap();
        let vfs = Vfs::new(VfsConfig {
            volumes: vec![("ENV".to_string(), tmp.path().join("env"))],
            assigns: vec![],
            auto_assign_root: None,
            cwd: "ENV:".to_string(),
            ..Default::default()
        })
        .expect("build vfs");
        (FlatMemory::new(0x1000), DosState::new(Some(vfs)), tmp)
    }

    #[test]
    fn a_latin1_global_name_is_a_file_of_that_name_in_env() {
        let (mut mem, mut dos, tmp) = setup_with_env();
        write_c_string(&mut mem, 0x100, b"caf\xE9");
        write_c_string(&mut mem, 0x200, b"x");
        set_var(&mem, &mut dos, 0x100, 0x200, -1, GVF_GLOBAL_ONLY).expect("set should succeed");
        let names: Vec<String> = fs::read_dir(tmp.path().join("env"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["caf\u{e9}"], "not caf\u{fffd}");
        let len = get_var(&mut mem, &mut dos, 0x100, 0x300, 8, GVF_GLOBAL_ONLY).unwrap();
        assert_eq!(len, 1);
    }

    #[test]
    fn global_set_then_get_round_trips_through_a_real_file() {
        let (mut mem, mut dos, tmp) = setup_with_env();
        write_c_string(&mut mem, 0x100, b"GREETING");
        write_c_string(&mut mem, 0x200, b"hello");
        set_var(&mem, &mut dos, 0x100, 0x200, -1, GVF_GLOBAL_ONLY).expect("set should succeed");

        assert_eq!(
            fs::read(tmp.path().join("env").join("GREETING")).expect("file should exist"),
            b"hello"
        );

        let len = get_var(&mut mem, &mut dos, 0x100, 0x300, 32, GVF_GLOBAL_ONLY)
            .expect("get should succeed");
        assert_eq!(len, 5);
        assert_eq!(read_c_string(&mem, 0x300), b"hello");
    }

    #[test]
    fn global_delete_of_missing_var_succeeds_silently() {
        let (mut mem, mut dos, _tmp) = setup_with_env();
        write_c_string(&mut mem, 0x100, b"NOPE");
        set_var(&mem, &mut dos, 0x100, 0, 0, GVF_GLOBAL_ONLY)
            .expect("delete of missing global var should succeed");
    }

    #[test]
    fn global_delete_removes_the_real_file() {
        let (mut mem, mut dos, tmp) = setup_with_env();
        write_c_string(&mut mem, 0x100, b"TEMP");
        write_c_string(&mut mem, 0x200, b"x");
        set_var(&mem, &mut dos, 0x100, 0x200, -1, GVF_GLOBAL_ONLY).expect("set should succeed");
        set_var(&mem, &mut dos, 0x100, 0, 0, GVF_GLOBAL_ONLY).expect("delete should succeed");

        assert!(!tmp.path().join("env").join("TEMP").exists());
        let err = get_var(&mut mem, &mut dos, 0x100, 0x300, 8, GVF_GLOBAL_ONLY).unwrap_err();
        assert_eq!(err, ERROR_OBJECT_NOT_FOUND);
    }

    #[test]
    fn get_var_falls_back_to_global_when_not_found_locally() {
        // No flags: real GetVar checks local first, then global.
        let (mut mem, mut dos, _tmp) = setup_with_env();
        write_c_string(&mut mem, 0x100, b"ONLYGLOBAL");
        write_c_string(&mut mem, 0x200, b"from-env");
        set_var(&mem, &mut dos, 0x100, 0x200, -1, GVF_GLOBAL_ONLY).expect("set should succeed");

        let len = get_var(&mut mem, &mut dos, 0x100, 0x300, 32, 0).expect("get should succeed");
        assert_eq!(len, 8);
        assert_eq!(read_c_string(&mem, 0x300), b"from-env");
    }

    #[test]
    fn get_var_prefers_local_over_global_when_both_exist() {
        let (mut mem, mut dos, _tmp) = setup_with_env();
        write_c_string(&mut mem, 0x100, b"DUP");
        write_c_string(&mut mem, 0x200, b"global-value");
        set_var(&mem, &mut dos, 0x100, 0x200, -1, GVF_GLOBAL_ONLY).expect("set should succeed");
        write_c_string(&mut mem, 0x400, b"local-value");
        set_var(&mem, &mut dos, 0x100, 0x400, -1, 0).expect("set should succeed");

        let len = get_var(&mut mem, &mut dos, 0x100, 0x300, 32, 0).expect("get should succeed");
        assert_eq!(len, 11);
        assert_eq!(read_c_string(&mem, 0x300), b"local-value");
    }

    #[test]
    fn get_var_local_only_does_not_fall_back_to_global() {
        let (mut mem, mut dos, _tmp) = setup_with_env();
        write_c_string(&mut mem, 0x100, b"ONLYGLOBAL");
        write_c_string(&mut mem, 0x200, b"from-env");
        set_var(&mem, &mut dos, 0x100, 0x200, -1, GVF_GLOBAL_ONLY).expect("set should succeed");

        let err = get_var(&mut mem, &mut dos, 0x100, 0x300, 8, GVF_LOCAL_ONLY).unwrap_err();
        assert_eq!(err, ERROR_OBJECT_NOT_FOUND);
    }

    // --- End-to-end: real A-line trap dispatch ---

    use crate::backend::{M68kCpu, TRAP_TABLE_END};
    use crate::dispatch::{Runtime, StartConfig};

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
    fn end_to_end_set_var_then_get_var_via_trap_dispatch() {
        let mut words = Vec::new();
        let name_idx = push_move_imm_to_d(&mut words, 1, 0);
        let val_idx = push_move_imm_to_d(&mut words, 2, 0);
        push_move_imm_to_d(&mut words, 3, 0xFFFF_FFFF); // size = -1
        push_move_imm_to_d(&mut words, 4, 0); // flags = 0
        push_jsr(&mut words, 6, -900); // SetVar(a6)

        let name2_idx = push_move_imm_to_d(&mut words, 1, 0);
        let out_idx = push_move_imm_to_d(&mut words, 2, 0);
        push_move_imm_to_d(&mut words, 3, 16); // buffer capacity
        push_move_imm_to_d(&mut words, 4, 0); // flags = 0
        push_jsr(&mut words, 6, -906); // GetVar(a6)
        words.push(RTS);

        let name = b"GREETING";
        let val = b"hi";
        let name_addr = TRAP_TABLE_END + (words.len() as u32) * 2;
        let val_addr = name_addr + name.len() as u32 + 1;
        let out_addr = (val_addr + val.len() as u32 + 1 + 3) & !3;
        patch_imm32(&mut words, name_idx, name_addr);
        patch_imm32(&mut words, val_idx, val_addr);
        patch_imm32(&mut words, name2_idx, name_addr);
        patch_imm32(&mut words, out_idx, out_addr);

        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, TRAP_TABLE_END, &words);
        write_c_string(&mut mem, name_addr, name);
        write_c_string(&mut mem, val_addr, val);

        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry: TRAP_TABLE_END,
                load_end: out_addr + 16,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        let mut out = Vec::new();
        let code = rt.run(&mut out, None).expect("run should succeed");
        assert_eq!(code, 2, "GetVar should report 2 characters copied");
        assert_eq!(read_c_string(rt.memory(), out_addr), b"hi");
    }

    // FindVar (issue #299)

    /// The process whose `pr_LocalVars` the tests use.
    const PROC: u32 = 0x400;

    fn heap_and_mem() -> (GuestHeap, FlatMemory, DosState) {
        let mut mem = FlatMemory::new(0x2_0000);
        mem.write_u8(PROC + 8, NT_PROCESS); // ln_Type
        crate::execlist::init_list_header(&mut mem, PROC + PR_LOCALVARS_OFFSET);
        (GuestHeap::new(0x1000, 0x1_0000), mem, DosState::new(None))
    }

    /// `SetVar` of a local variable as the handler does it, so the node
    /// in `pr_LocalVars` stays in step.
    fn set_local(
        heap: &mut GuestHeap,
        mem: &mut FlatMemory,
        dos: &mut DosState,
        name_ptr: u32,
        buffer_ptr: u32,
    ) {
        set_var(mem, dos, name_ptr, buffer_ptr, -1, 0).unwrap();
        let name = read_c_string(mem, name_ptr);
        sync_local_var_node(heap, mem, dos, PROC, &name);
    }

    /// The names in `PROC`'s `pr_LocalVars`, in list order.
    fn local_var_names(mem: &FlatMemory) -> Vec<Vec<u8>> {
        let mut names = Vec::new();
        let mut node = mem.read_u32(PROC + PR_LOCALVARS_OFFSET);
        while mem.read_u32(node) != 0 {
            names.push(read_c_string(mem, mem.read_u32(node + 10)));
            node = mem.read_u32(node);
        }
        names
    }

    #[test]
    fn runtime_set_local_var_links_a_node_into_the_initial_process() {
        let mut mem = FlatMemory::new(0x2_0000);
        load_words(&mut mem, TRAP_TABLE_END, &[RTS]);
        let mut rt = Runtime::new(
            M68kCpu::new(),
            mem,
            StartConfig {
                entry: TRAP_TABLE_END,
                load_end: TRAP_TABLE_END + 2,
                args: Vec::new(),
                ..StartConfig::default()
            },
        );
        rt.set_local_var(b"Mixed", b"x");

        let mem = rt.memory();
        let task = mem.read_u32(crate::dispatch::EXEC_LIBRARY_BASE + 276); // ThisTask
        let node = mem.read_u32(task + PR_LOCALVARS_OFFSET); // mlh_Head
        assert_eq!(read_c_string(mem, mem.read_u32(node + 10)), b"Mixed");
        assert_eq!(read_c_string(mem, mem.read_u32(node + 16)), b"x");
        assert_eq!(
            mem.read_u32(node),
            task + PR_LOCALVARS_OFFSET + 4,
            "the only node"
        );
    }

    #[test]
    fn set_var_links_its_node_into_pr_local_vars_by_name() {
        let (mut heap, mut mem, mut dos) = heap_and_mem();
        write_c_string(&mut mem, 0x200, b"value");
        let vars = [
            (0x100, &b"b"[..]),
            (0x110, b"A"),
            (0x120, b"c"),
            (0x130, b"_x"),
        ];
        for (addr, name) in vars {
            write_c_string(&mut mem, addr, name);
            set_local(&mut heap, &mut mem, &mut dos, addr, 0x200);
        }
        // Sorted ignoring case as Stricmp does, folded to lower case, so
        // '_' comes before the letters; named as the program spelled them.
        assert_eq!(local_var_names(&mem), [&b"_x"[..], b"A", b"b", b"c"]);

        set_var(&mem, &mut dos, 0x100, 0, 0, 0).unwrap();
        sync_local_var_node(&mut heap, &mut mem, &mut dos, PROC, b"b");
        assert_eq!(local_var_names(&mem), [&b"_x"[..], b"A", b"c"]);
    }

    #[test]
    fn spelled_local_vars_come_in_pr_local_vars_order() {
        let vars = HashMap::from([
            ("B".to_string(), b"2".to_vec()),
            ("_X".to_string(), b"3".to_vec()),
            ("A".to_string(), b"1".to_vec()),
        ]);
        let names = HashMap::from([("B".to_string(), b"b".to_vec())]);
        // '_' sorts before the letters once folded to lower case.
        assert_eq!(
            spelled_local_vars(&vars, &names),
            [
                (b"_X".to_vec(), b"3".to_vec()),
                (b"A".to_vec(), b"1".to_vec()),
                (b"b".to_vec(), b"2".to_vec()),
            ]
        );
    }

    #[test]
    fn a_plain_tasks_variables_get_nodes_that_are_not_linked() {
        // A struct Task has no pr_LocalVars: nothing may be read or written
        // at that offset.
        const TASK: u32 = 0x600;
        let (mut heap, mut mem, mut dos) = heap_and_mem();
        mem.write_u8(TASK + 8, 1); // ln_Type NT_TASK
        mem.write_u32(TASK + PR_LOCALVARS_OFFSET, 0xDEAD_BEEF);
        write_c_string(&mut mem, 0x100, b"V");
        write_c_string(&mut mem, 0x200, b"one");
        let baseline = heap.live_alloc_count();

        set_var(&mem, &mut dos, 0x100, 0x200, -1, 0).unwrap();
        sync_local_var_node(&mut heap, &mut mem, &mut dos, TASK, b"V");
        let lv = find_var(&mut heap, &mut mem, &mut dos, TASK, 0x100, LV_VAR).unwrap();
        assert_eq!(read_c_string(&mem, mem.read_u32(lv + 16)), b"one");

        set_var(&mem, &mut dos, 0x100, 0, 0, 0).unwrap();
        sync_local_var_node(&mut heap, &mut mem, &mut dos, TASK, b"V");
        assert_eq!(heap.live_alloc_count(), baseline);
        assert_eq!(mem.read_u32(TASK + PR_LOCALVARS_OFFSET), 0xDEAD_BEEF);
    }

    #[test]
    fn find_var_returns_a_local_var_struct_for_a_set_variable_299() {
        let (mut heap, mut mem, mut dos) = heap_and_mem();
        write_c_string(&mut mem, 0x100, b"findvar-test");
        write_c_string(&mut mem, 0x200, b"value");
        set_var(&mem, &mut dos, 0x100, 0x200, -1, GVF_LOCAL_ONLY).unwrap();

        let lv = find_var(&mut heap, &mut mem, &mut dos, PROC, 0x100, LV_VAR).unwrap();
        assert_eq!(mem.read_u8(lv + 8), 0, "ln_Type is LV_VAR");
        assert_eq!(read_c_string(&mem, mem.read_u32(lv + 10)), b"findvar-test");
        assert_eq!(read_c_string(&mem, mem.read_u32(lv + 16)), b"value");
        assert_eq!(mem.read_u32(lv + 20), 5, "lv_Len");

        // Same variable, any case: the same node.
        write_c_string(&mut mem, 0x110, b"FINDVAR-test");
        assert_eq!(
            find_var(&mut heap, &mut mem, &mut dos, PROC, 0x110, LV_VAR),
            Ok(lv)
        );
    }

    #[test]
    fn find_var_misses_are_not_found_and_alias_type_is_not_found_299() {
        let (mut heap, mut mem, mut dos) = heap_and_mem();
        write_c_string(&mut mem, 0x100, b"nope");
        assert_eq!(
            find_var(&mut heap, &mut mem, &mut dos, PROC, 0x100, LV_VAR),
            Err(ERROR_OBJECT_NOT_FOUND)
        );

        write_c_string(&mut mem, 0x200, b"x");
        set_var(&mem, &mut dos, 0x100, 0x200, -1, 0).unwrap();
        assert_eq!(
            find_var(&mut heap, &mut mem, &mut dos, PROC, 0x100, LV_ALIAS),
            Err(ERROR_OBJECT_NOT_FOUND)
        );
        assert!(find_var(&mut heap, &mut mem, &mut dos, PROC, 0x100, LV_VAR).is_ok());
    }

    #[test]
    fn set_var_again_updates_the_node_in_place_299() {
        let (mut heap, mut mem, mut dos) = heap_and_mem();
        write_c_string(&mut mem, 0x100, b"V");
        write_c_string(&mut mem, 0x200, b"one");
        set_local(&mut heap, &mut mem, &mut dos, 0x100, 0x200);
        let lv = find_var(&mut heap, &mut mem, &mut dos, PROC, 0x100, LV_VAR).unwrap();

        // Shorter, then much longer: the node address a guest holds stays
        // valid and reads the new value either way.
        for new in [&b"x"[..], &b"a considerably longer value"[..]] {
            write_c_string(&mut mem, 0x200, new);
            set_local(&mut heap, &mut mem, &mut dos, 0x100, 0x200);
            assert_eq!(
                find_var(&mut heap, &mut mem, &mut dos, PROC, 0x100, LV_VAR),
                Ok(lv)
            );
            assert_eq!(read_c_string(&mem, mem.read_u32(lv + 16)), new);
            assert_eq!(mem.read_u32(lv + 20), new.len() as u32);
        }
    }

    #[test]
    fn deleting_a_variable_frees_its_find_var_node_299() {
        let (mut heap, mut mem, mut dos) = heap_and_mem();
        write_c_string(&mut mem, 0x100, b"V");
        write_c_string(&mut mem, 0x200, b"one");
        let baseline = heap.live_alloc_count();
        set_var(&mem, &mut dos, 0x100, 0x200, -1, 0).unwrap();
        find_var(&mut heap, &mut mem, &mut dos, PROC, 0x100, LV_VAR).unwrap();
        assert_eq!(heap.live_alloc_count(), baseline + 3);

        set_var(&mem, &mut dos, 0x100, 0, 0, 0).unwrap();
        sync_local_var_node(&mut heap, &mut mem, &mut dos, PROC, b"V");
        assert_eq!(heap.live_alloc_count(), baseline);
        assert_eq!(
            find_var(&mut heap, &mut mem, &mut dos, PROC, 0x100, LV_VAR),
            Err(ERROR_OBJECT_NOT_FOUND)
        );
    }

    #[test]
    fn find_var_on_a_full_heap_is_no_free_store_not_missing_299() {
        let (_, mut mem, mut dos) = heap_and_mem();
        let mut heap = GuestHeap::new(0x1000, 0x20);
        write_c_string(&mut mem, 0x100, b"V");
        write_c_string(&mut mem, 0x200, b"one");
        set_var(&mem, &mut dos, 0x100, 0x200, -1, 0).unwrap();
        let baseline = heap.live_alloc_count();
        assert_eq!(
            find_var(&mut heap, &mut mem, &mut dos, PROC, 0x100, LV_VAR),
            Err(ERROR_NO_FREE_STORE)
        );
        assert_eq!(heap.live_alloc_count(), baseline, "partial blocks go back");
    }
}
