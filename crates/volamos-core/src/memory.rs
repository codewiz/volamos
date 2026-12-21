//! A minimal, flat guest address space.
//!
//! The m68k guest CPU is big-endian, so all multi-byte accesses here use
//! big-endian byte order regardless of the host's native endianness.
//!
//! # Optional sanitizer
//!
//! [`FlatMemory`] can optionally carry a [`crate::sanitize::ShadowMap`]
//! (installed with [`FlatMemory::enable_sanitizer`], off by default --
//! see the CLI's `--sanitize` flag). When installed, every access path
//! below (`read_u8`/`write_u8` and all four overridden multi-byte fast
//! paths) checks/updates it first; when not installed, every access is
//! exactly as fast and exactly as total as before this feature existed
//! -- one `Option` check (via [`FlatMemory::shadow_mut`]/[`FlatMemory::
//! shadow`]) per access, not per byte.
//!
//! The shadow map lives *inside* `FlatMemory` rather than as a separate
//! wrapper type implementing [`AddressSpace`]: [`crate::cpu::Cpu::
//! Memory`] is a single concrete associated type (`FlatMemory`, see
//! `crate::backend`'s module doc on why), so a generic wrapper would
//! need threading a type parameter through the entire runtime for a
//! feature that's off by default. An `Option` field is far simpler and
//! costs nothing when unused.

use crate::memmap::RegionKind;
use crate::sanitize::ShadowMap;

/// The width of one guest CPU store, as seen by a [`StorePort`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreSize {
    /// A byte store.
    Byte,
    /// A word store.
    Word,
    /// A long store.
    Long,
}

/// A device-style, write-only port at a fixed guest address, fed by guest
/// CPU stores (the debug ports -- see [`crate::uaedebug`], [`crate::emu68debug`]).
///
/// Installed with [`FlatMemory::add_store_port`]. Stores are offered to
/// the ports in [`crate::backend`]'s [`m68k::AddressBus`] implementation,
/// **before** the bounds check, the sanitizer shadow map and the backing
/// bytes: the address needn't be backed by RAM (it may be far outside
/// `--ram`), a claimed store never reaches memory, and it is never a
/// sanitizer violation. Library-handler writes through [`AddressSpace`]
/// are not guest stores and are never offered. Reads are not intercepted.
pub trait StorePort {
    /// Whether a store at `addr` belongs to this port, judged on the
    /// address exactly as the CPU core presents it (68000/68010 cores
    /// present the 24-bit-masked address).
    fn claims(&self, addr: u32) -> bool;

    /// Whether a store of `size` at `addr` belongs to this port. Defaults
    /// to [`Self::claims`]; a port that must let some widths fall through
    /// to ordinary memory (the Emu68 port is byte-only) overrides it.
    /// This is what the store path actually asks.
    fn claims_store(&self, addr: u32, _size: StoreSize) -> bool {
        self.claims(addr)
    }

    /// Handles a claimed store. `mem` is the guest memory, for ports that
    /// need to read it (e.g. a string the guest points at).
    fn store(&mut self, mem: &dyn AddressSpace, addr: u32, value: u32, size: StoreSize);
}

/// A byte-addressable memory space that a [`Cpu`](crate::cpu::Cpu)
/// implementation can read from and write to.
///
/// Multi-byte reads/writes use m68k (big-endian) byte order.
///
/// Out-of-range behavior is deliberately simple and total (no `Result`,
/// no panics): reads past the end of the backing store return `0`, and
/// writes past the end of the backing store are silently ignored. This
/// keeps the trait ergonomic for a CPU core's hot path; callers that need
/// to detect bad guest addresses (e.g. to raise a bus error) should check
/// bounds themselves via [`AddressSpace::len`] before accessing. (For a
/// [`FlatMemory`] built from a split [`crate::memmap::MemoryLayout`],
/// `len` is the size of the primary segment only -- the RAM contiguous
/// from address 0 -- and [`FlatMemory::ranges`] lists all of it; issue
/// #332.)
pub trait AddressSpace {
    /// The size in bytes of this address space.
    fn len(&self) -> usize;

    /// Whether every byte of `[addr, addr + len)` is backed by memory.
    /// For the default single-range address space that is just "below
    /// [`AddressSpace::len`]"; a [`FlatMemory`] with several segments
    /// answers for all of them.
    fn is_mapped(&self, addr: u32, len: u32) -> bool {
        u64::from(addr) + u64::from(len) <= self.len() as u64
    }

    /// Returns `true` if this address space has zero bytes.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Guest-CPU bus accesses observed so far, as `(reads, writes)`.
    /// `(0, 0)` by default, for address spaces that don't count --
    /// counting is [`FlatMemory`]'s job and only meaningful under
    /// `--clock-mhz`; see [`FlatMemory::access_counts`] for why the count
    /// lives in the `m68k::AddressBus` impl rather than here.
    fn bus_access_counts(&self) -> (u64, u64) {
        (0, 0)
    }

    /// `--mem-wait`'s modeled data-cache counts, as `(data reads, read
    /// line fills, read hits, writes)` -- `None` by default, like
    /// [`AddressSpace::shadow`], for address spaces with no model
    /// installed. See [`FlatMemory::mem_timing_counts`].
    fn mem_timing_counts(&self) -> Option<MemTimingCounts> {
        None
    }

    /// Reads a single byte. Returns `0` if `addr` is out of range.
    fn read_u8(&self, addr: u32) -> u8;

    /// Writes a single byte. Silently ignored if `addr` is out of range.
    fn write_u8(&mut self, addr: u32, value: u8);

    /// Clears any sanitizer poison over `[addr, addr + len)`, a block the
    /// guest heap has just handed out (issue #95).
    ///
    /// **Called by [`crate::guestmem::GuestHeap::alloc_with_requested`],
    /// which is the only place that should:** the heap recycles
    /// addresses, so a fresh block may still carry the
    /// `PoisonReason::Freed` marking of the previous allocation, and
    /// writing over it does not clear that (the shadow map heals
    /// `Uninit` bytes but records and keeps `Unaddressable` ones). Doing
    /// it at the one point where a block leaves the heap's control --
    /// rather than in each of the four dozen handlers that allocate --
    /// is what keeps a new allocation site from silently reintroducing
    /// the bug; see that method's doc for the full reasoning.
    ///
    /// Default: nothing to do, for address spaces with no shadow map.
    fn clear_fresh_block(&mut self, _addr: u32, _len: u32) {}

    /// Reads a big-endian 16-bit value. Any byte that falls out of range
    /// reads as `0`.
    fn read_u16(&self, addr: u32) -> u16 {
        let hi = self.read_u8(addr) as u16;
        let lo = self.read_u8(addr.wrapping_add(1)) as u16;
        (hi << 8) | lo
    }

    /// Writes a big-endian 16-bit value. Any byte that falls out of range
    /// is silently dropped.
    fn write_u16(&mut self, addr: u32, value: u16) {
        self.write_u8(addr, (value >> 8) as u8);
        self.write_u8(addr.wrapping_add(1), value as u8);
    }

    /// Reads a big-endian 32-bit value. Any byte that falls out of range
    /// reads as `0`.
    fn read_u32(&self, addr: u32) -> u32 {
        let hi = self.read_u16(addr) as u32;
        let lo = self.read_u16(addr.wrapping_add(2)) as u32;
        (hi << 16) | lo
    }

    /// Writes a big-endian 32-bit value. Any byte that falls out of range
    /// is silently dropped.
    fn write_u32(&mut self, addr: u32, value: u32) {
        self.write_u16(addr, (value >> 16) as u16);
        self.write_u16(addr.wrapping_add(2), value as u16);
    }

    /// The sanitizer shadow map this address space carries, if any.
    ///
    /// This lives on the trait (defaulting to `None`) rather than only
    /// as an inherent method on [`FlatMemory`] because the library-call
    /// handlers that need to poison and un-poison ranges --
    /// `crate::execmem`'s `AllocMem`/`FreeMem` above all -- are generic
    /// over `C: Cpu` and so only ever see their memory as
    /// `C::Memory: AddressSpace`, never as the concrete `FlatMemory`.
    /// Without these two methods the shadow map would be installed but
    /// unreachable from precisely the code that knows where allocations
    /// begin and end.
    fn shadow(&self) -> Option<&crate::sanitize::ShadowMap> {
        None
    }

    /// Mutable counterpart to [`AddressSpace::shadow`]. Defaults to
    /// `None` so an address space with no sanitizer support needs no
    /// boilerplate.
    fn shadow_mut(&mut self) -> Option<&mut crate::sanitize::ShadowMap> {
        None
    }

    /// Reads one byte without consulting the shadow map. Lives on the
    /// trait for the same reason [`AddressSpace::shadow`] does:
    /// `crate::execmem`'s `CopyMem`/`CopyMemQuick` handler (issue
    /// #232) is generic over `C: Cpu` and so only ever sees its memory
    /// as `C::Memory: AddressSpace`, never as the concrete
    /// [`FlatMemory`] whose own [`FlatMemory::peek_u8`] this forwards
    /// to. The default falls back to the checked [`AddressSpace::
    /// read_u8`] -- reintroducing this issue's noise for a
    /// hypothetical address space with no sanitizer concept at all is
    /// harmless, since there is no shadow map there to report through.
    fn peek_u8(&self, addr: u32) -> u8 {
        self.read_u8(addr)
    }

    /// Write counterpart to [`AddressSpace::peek_u8`], forwarding to
    /// [`FlatMemory::poke_u8`]. The default falls back to the checked
    /// [`AddressSpace::write_u8`] for the same reason `peek_u8`'s does.
    fn poke_u8(&mut self, addr: u32, value: u8) {
        self.write_u8(addr, value);
    }

    /// Invalidates the modeled instruction cache (`--cache`, issue
    /// #148), if one is installed.
    ///
    /// This lives on the trait (defaulting to a no-op) for the same
    /// reason [`AddressSpace::shadow`] does: `crate::execmem`'s
    /// `CacheClearU`/`CacheClearE` handlers -- the only callers -- are
    /// generic over `C: Cpu` and so only ever see their memory as
    /// `C::Memory: AddressSpace`, never as the concrete [`FlatMemory`].
    ///
    /// Always invalidates everything rather than modeling a
    /// partial-range clear, matching real `CacheClearE`'s own
    /// documented latitude to do exactly that ("regardless of the
    /// length given, the function will determine the most efficient
    /// way to implement the operation... the entire cache may be
    /// cleared" -- real 68030 hardware does this too) -- there is no
    /// cached *data* to lose by over-invalidating, only hit/miss
    /// timing to reset, so a full clear is simpler and just as
    /// correct as a precise one.
    fn invalidate_icache(&mut self) {}

    /// Drops every line of `--mem-wait`'s modeled data cache (see
    /// [`FlatMemory::enable_mem_timing`]). Separate from
    /// [`AddressSpace::invalidate_icache`] because `CacheClearE`'s
    /// `caches` argument names the two independently
    /// (`CACRF_ClearI`/`CACRF_ClearD`): a guest that clears the data
    /// cache after a DMA transfer must not have its instruction cache
    /// flushed as a side effect, nor the reverse. `CacheClearU`
    /// (unified) clears both.
    ///
    /// Default: nothing to do, for address spaces with no model.
    fn invalidate_dcache(&mut self) {}
}

/// A data cache plus memory latency model for `--mem-wait` (issue
/// #148) -- see [`FlatMemory::enable_mem_timing`].
///
/// Where [`IcacheModel`] answers "was this fetch cached?" for the
/// `m68k` crate's own timing tables, this one answers "what did this
/// access cost?" and bills it. The crate has no mechanism for a bus to
/// hand wait states back to the core (`AddressBus::sync` is outbound
/// only, and is not even called above the 68010 -- see
/// `prefetch_enabled`), so the clocks are accumulated here and folded
/// into the run's total by `crate::backend`'s `run_via_cycles`, which
/// already owns that total.
///
/// # Why a cache is not optional here
///
/// Issue #105 considered a flat per-access charge and rejected it:
/// billing bus latency for every access "would bill at bus rate where
/// silicon serves from cache -- replacing a documented gap with a
/// plausible wrong number". That objection is the reason this type
/// exists in this shape. The numbers it is calibrated against
/// (Copperline's `accelprobe` on a real A4000/A3640 at 25 MHz: 32.6
/// CPU clocks for a motherboard-RAM read, 9.2 for a write) were
/// measured with a **16-byte stride**, i.e. one full line fill per
/// access. Charging 32.6 per access rather than per line fill would
/// therefore overcharge ordinary sequential code roughly fourfold --
/// the same class of plausible wrong number, just with a citation
/// attached. Lines, not accesses, are what the probe measured and what
/// this bills.
///
/// # The model
///
/// Direct-mapped, one tag per [`Self::LINE_SIZE`]-byte line, exactly
/// as [`IcacheModel`] is (and as Copperline's `src/cache.rs`, cited as
/// a design reference in issue #148, models both caches -- GPL-3.0, so
/// a reference rather than shared code). Tags only: cached *contents*
/// are never modeled, since a guest read always returns real current
/// memory. Three deliberate simplifications:
///
/// - **Write-through, no write-allocate.** A write costs
///   [`Self::write_clocks`] and leaves cache residency alone. Real
///   68040/060 data caches are copyback and 4-way; Copperline's model
///   documents why write-through is enough for timing purposes, and
///   the measured write cost (9.2 clocks, 3.5x cheaper than a read) is
///   a write-through cost.
/// - **Reads are billed per line, writes per access.** A read that
///   spans two lines (an unaligned longword) bills both.
/// - **No cache at all when sized 0**, which is the right answer for a
///   plain 68020: it has an instruction cache and no data cache, so
///   every data read really is a bus access.
///
/// # One known bias, upward
///
/// The charge is *added to* whatever the crate's own timing model
/// already billed for the access. That model assumes zero wait states,
/// but it is not free: an 040 cache-hit load costs a clock or two in
/// its class table, and the measured line-fill figure is the whole
/// cost of the access on real silicon, not the increment over a hit.
/// So a fill is billed roughly one to two clocks high out of 32.6 --
/// about 5%, in the direction of memory looking slightly worse than it
/// is. Subtracting a nominal hit cost would need a per-CPU,
/// per-addressing-mode figure the crate doesn't expose; billing the
/// measured number and saying so beats inventing one. Systematic bias
/// in a fixed direction also largely cancels in the A/B comparisons
/// this exists for.
///
/// Instruction fetches are deliberately *not* billed here -- see
/// [`FlatMemory::enable_mem_timing`]'s doc for why that needs
/// something this model cannot currently give it.
/// What `--mem-wait`'s model observed, for the CLI's exit report.
///
/// `reads` is per access; `fills`/`hits` are per *line*, so they need
/// not sum to it (an unaligned access touching two lines counts once
/// as a read and twice as a line). `evictions` is dirty-line
/// writebacks, which is where a copyback cache's store traffic
/// actually reaches the bus.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemTimingCounts {
    pub reads: u64,
    pub fills: u64,
    pub hits: u64,
    pub writes: u64,
    pub evictions: u64,
    /// Of `reads`/`writes`, the ones to a cache-inhibited class (chip or
    /// slow RAM with its own cost, issue #580): each a bus access, none
    /// of them in `fills`/`hits`.
    pub uncached_reads: u64,
    pub uncached_writes: u64,
}

/// One part's data-cache organization, for
/// [`FlatMemory::enable_mem_timing`]: total size, associativity, and
/// whether stores are copyback (as AmigaOS configures the 68040/68060)
/// or write-through (the 68030, which has no copyback mode).
///
/// Set-associativity is not a refinement for its own sake. codewiz
/// benchmarked #286's first direct-mapped version against Benchwork
/// and found conflict misses swamping the signal: two GCC builds of
/// Dhrystone with *identical* read and write counts differed by 50% in
/// line fills (81,085 vs 121,060) purely from two hot addresses
/// aliasing, worth 4.5% of runtime -- on a working set that fits 4 KB
/// several times over, where the real 4-way part would have held both.
/// Noise like that is larger than most effects a compiler change
/// produces, which defeats the entire purpose of the flag.
#[derive(Clone, Copy, Debug)]
pub struct DcacheGeometry {
    /// Total data-cache size in bytes; `0` for a part with none.
    pub bytes: u32,
    /// Lines per set; `1` is direct-mapped.
    pub ways: usize,
    /// Whether stores are copyback rather than write-through.
    pub copyback: bool,
}

/// `--mem-wait`'s measured costs in CPU clocks: one read line fill,
/// and one line's worth of writing (per store when write-through, per
/// dirty-line eviction when copyback).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MemWaitCosts {
    pub read_line_clocks: f64,
    pub write_clocks: f64,
}

/// What one class of RAM costs under `--mem-wait`, when it differs from
/// the rest (issue #580).
///
/// `cached` says how the data cache treats it. Chip and slow RAM are
/// **cache-inhibited** on real hardware -- the custom chips write them
/// by DMA, so `68040.library` maps them that way (Copperline's data
/// cache likewise "only covers expansion RAM/ROM") -- and an access to
/// one is a bus access of its own: no line is filled, so four longwords
/// from one line cost four accesses, and a store always reaches the
/// bus. For those the costs are **per access**. For fast, Zorro III and
/// accelerator RAM they are the usual per-line-fill and per-line-write
/// costs, through the data cache.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RegionCost {
    pub costs: MemWaitCosts,
    pub cached: bool,
}

/// `--mem-wait`'s whole model: the costs that apply to all of memory,
/// and the classes of RAM that differ from them.
///
/// With no class overridden ([`Self::uniform`]) every access is billed
/// through the data cache at `base`, as before there were classes. A
/// class is overridden with [`Self::with_region`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MemWaitModel {
    pub base: MemWaitCosts,
    /// Indexed by [`RegionKind::index`]; `None` means `base`.
    pub regions: [Option<RegionCost>; RegionKind::COUNT],
}

impl MemWaitModel {
    /// All of memory at `base`, cached.
    pub fn uniform(base: MemWaitCosts) -> Self {
        Self {
            base,
            regions: [None; RegionKind::COUNT],
        }
    }

    /// `self` with `kind` costed as `cost`.
    #[must_use]
    pub fn with_region(mut self, kind: RegionKind, cost: RegionCost) -> Self {
        self.regions[kind.index()] = Some(cost);
        self
    }

    /// The cost given for `kind`, if any.
    pub fn region(&self, kind: RegionKind) -> Option<RegionCost> {
        self.regions[kind.index()]
    }
}

impl From<MemWaitCosts> for MemWaitModel {
    fn from(base: MemWaitCosts) -> Self {
        Self::uniform(base)
    }
}

/// What a misaligned data access costs, see
/// [`FlatMemory::set_misaligned_costs`]: `clocks` more than an aligned one
/// if it crosses a multiple of `boundary` bytes.
#[derive(Clone, Copy, Default)]
pub(crate) struct MisalignedCost {
    /// A power of two, unless `clocks` is 0.
    pub(crate) boundary: u32,
    pub(crate) clocks: u32,
}

impl MisalignedCost {
    #[inline]
    fn clocks_for(self, address: u32, len: u32) -> u64 {
        debug_assert!(len.is_power_of_two());
        debug_assert!(self.clocks == 0 || self.boundary.is_power_of_two());
        if self.clocks != 0 && (address & (self.boundary - 1)) + len > self.boundary {
            u64::from(self.clocks)
        } else {
            0
        }
    }
}

/// How a modeled data cache handles stores -- the difference between
/// what the 68030 does and what AmigaOS makes the 68040/68060 do.
///
/// Found by codewiz benchmarking #286 against Benchwork: billing every
/// store at bus rate overcharged store-heavy code badly enough to flip
/// the sign of an A/B comparison (sha512 swung from 5% faster to 8%
/// slower between two GCC builds depending only on how stores were
/// billed), because a real AmigaOS machine isn't paying for most of
/// them.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum WritePolicy {
    /// Every store reaches memory and is charged; a store never
    /// allocates a line. The 68030's data cache, which has no copyback
    /// mode at all.
    WriteThrough,
    /// A store that hits stays in the cache and costs nothing on the
    /// bus; a store that misses allocates the line (reading it in
    /// first, as the 68040 does); the bus is paid once, as a single
    /// 16-byte burst, when a dirty line is evicted.
    ///
    /// This is what programs actually run under on the Amiga:
    /// `68040.library` configures fast RAM copyback (`CM = 01` in the
    /// MMU descriptors, `CACRF_CopyBack` in `CACR`), leaving chip RAM
    /// uncached or write-through, which is why every C2P routine has
    /// to flush the data cache before the Blitter reads its output. A
    /// stock 3.2.3 machine reports `(DATA: Cache CopyBack)` from `CPU`.
    CopyBack,
}

/// One modeled cache line: which line it holds, and whether a store has
/// dirtied it since.
#[derive(Clone, Copy)]
struct CacheLine {
    tag: Option<u32>,
    dirty: bool,
}

/// Selects which line of a set to replace.
///
/// The 68040's "pseudo-random" algorithm counts the cache accesses, modulo 4
/// (MC68040UM, 4.1). In a loop, that counter can select the same line every
/// time. On real hardware, interrupts access the cache too, which changes
/// the count, but volamos has none. So this uses a pseudo-random number
/// generator.
///
/// The whole cache shares that counter, so two accesses in a row select
/// different ways, whatever their sets. A copy's write doesn't replace the
/// line just read, if both are in the same set. This doesn't select the same
/// way twice in a row either.
#[derive(Default)]
struct Replacement {
    random: u32,
    last: usize,
}

impl Replacement {
    fn select(&mut self, ways: usize) -> usize {
        self.random = self.random.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        if ways > 1 {
            let skip = (self.random >> 16) as usize % (ways - 1);
            self.last = (self.last + 1 + skip) % ways;
        }
        self.last
    }
}

struct MemTimingModel {
    /// `sets * ways` lines, indexed `set * ways + way`; empty means
    /// "no data cache", so every read misses. `ways == 1` is the
    /// direct-mapped case (the 68030).
    lines: Vec<CacheLine>,
    /// Number of sets; `0` when there is no cache.
    sets: usize,
    /// Associativity -- lines per set.
    ways: usize,
    replacement: Replacement,
    /// How stores behave -- see [`WritePolicy`].
    write_policy: WritePolicy,
    /// Clocks charged for one read line fill.
    read_line_clocks: f64,
    /// Clocks charged for one line's worth of writing: per store under
    /// [`WritePolicy::WriteThrough`], per dirty-line eviction under
    /// [`WritePolicy::CopyBack`]. The preset figure (9.2 on the A3640)
    /// was measured with a 16-byte-stride store loop on a machine
    /// running AmigaOS -- i.e. in copyback, one allocate plus one
    /// eviction burst per line -- so it is already the cost of writing
    /// a line, which is what makes it the right number for both.
    write_clocks: f64,
    /// Clocks charged but not yet handed to the cycle total, including
    /// the fractional part -- the measured costs are fractional (32.6,
    /// 9.2) and truncating each access to a whole clock would lose up
    /// to 2% of a read-heavy run and 7% of a write-heavy one.
    owed: f64,
    /// Read line fills and read hits -- both counted per *line*, so a
    /// read spanning two lines contributes to two of them.
    fills: u64,
    hits: u64,
    /// Data reads, counted per access, so it can be reconciled with
    /// the `--clock-mhz` report's own read count (which is also
    /// per-access, and additionally includes instruction fetches). Kept
    /// separate from `fills + hits` precisely because those two are
    /// per-line: reporting a line count as "reads" would disagree with
    /// the line above it for no visible reason.
    reads: u64,
    writes: u64,
    /// Dirty-line writebacks: copyback's share of the bus traffic, and
    /// the number that explains why a store-heavy run still costs
    /// something.
    evictions: u64,
    /// Accesses to a cache-inhibited class, see [`RegionCost`].
    uncached_reads: u64,
    uncached_writes: u64,
    /// The address ranges of the classes that have a cost of their own
    /// (`lo`, one past `hi`, index into [`Self::class_costs`]). Empty
    /// when none does, which is the case for every uniform model, so
    /// those pay one `is_empty` test per access.
    spans: Vec<(u32, u64, usize)>,
    class_costs: [Option<RegionCost>; RegionKind::COUNT],
}

impl MemTimingModel {
    /// 16 bytes: the 68040/68060 cache line, and the stride
    /// `accelprobe` used to measure the line-fill costs this model is
    /// calibrated against (see the type doc). Deliberately *not*
    /// [`IcacheModel::DEFAULT_LINE_SIZE`], whose longword "lines" are a
    /// residency approximation for the crate's cache-case flag rather
    /// than a fill unit.
    const LINE_SIZE: u32 = 16;

    /// `ways` lines per set, `dcache_bytes` total (so `sets =
    /// dcache_bytes / LINE_SIZE / ways`), with `write_policy` governing
    /// stores. `dcache_bytes == 0` models a part with no data cache at
    /// all; `ways == 1` is direct-mapped.
    fn new(
        dcache_bytes: u32,
        ways: usize,
        write_policy: WritePolicy,
        model: MemWaitModel,
        region_spans: &[(u32, u64, RegionKind)],
    ) -> Self {
        let MemWaitCosts {
            read_line_clocks,
            write_clocks,
        } = model.base;
        let spans = region_spans
            .iter()
            .filter(|&&(_, _, kind)| model.region(kind).is_some())
            .map(|&(lo, hi, kind)| (lo, hi, kind.index()))
            .collect();
        let ways = ways.max(1);
        let total_lines = (dcache_bytes / Self::LINE_SIZE) as usize;
        let sets = total_lines / ways;
        let empty = CacheLine {
            tag: None,
            dirty: false,
        };
        Self {
            lines: vec![empty; sets * ways],
            sets,
            ways,
            replacement: Replacement::default(),
            write_policy,
            read_line_clocks,
            write_clocks,
            owed: 0.0,
            fills: 0,
            hits: 0,
            reads: 0,
            writes: 0,
            evictions: 0,
            uncached_reads: 0,
            uncached_writes: 0,
            spans,
            class_costs: model.regions,
        }
    }

    /// The class of RAM `addr` is in, if it has a cost of its own.
    #[inline]
    fn region_cost(&self, addr: u32) -> Option<RegionCost> {
        if self.spans.is_empty() {
            return None;
        }
        self.spans
            .iter()
            .find(|&&(lo, hi, _)| addr >= lo && u64::from(addr) < hi)
            .and_then(|&(_, _, class)| self.class_costs[class])
    }

    /// What a line fill or a line's write costs at `addr`: its class's,
    /// or the model's own.
    #[inline]
    fn line_costs(&self, addr: u32) -> (f64, f64) {
        match self.region_cost(addr) {
            Some(cost) => (cost.costs.read_line_clocks, cost.costs.write_clocks),
            None => (self.read_line_clocks, self.write_clocks),
        }
    }

    fn line_base(addr: u32) -> u32 {
        addr & !(Self::LINE_SIZE - 1)
    }

    /// The set a line maps to.
    fn set_of(&self, line_base: u32) -> usize {
        (line_base / Self::LINE_SIZE) as usize % self.sets
    }

    /// Looks `line` up in its set. `Some(index)` into [`Self::lines`]
    /// on a hit.
    fn find(&self, line: u32) -> Option<usize> {
        let base = self.set_of(line) * self.ways;
        (base..base + self.ways).find(|&index| self.lines[index].tag == Some(line))
    }

    /// Brings `line` into its set, charging the read line fill, and
    /// charging a write for the victim's dirty data if it had any (a
    /// single 16-byte burst, as the hardware does). Returns the index
    /// it was placed at. Prefers an empty way.
    fn fill(&mut self, line: u32) -> usize {
        let base = self.set_of(line) * self.ways;
        let victim = (base..base + self.ways)
            .find(|&index| self.lines[index].tag.is_none())
            .unwrap_or_else(|| base + self.replacement.select(self.ways));

        if self.lines[victim].dirty {
            // Copyback only: a write-through cache never holds dirty
            // data, so this cannot fire there. The victim is written
            // back to its own class of RAM.
            self.evictions += 1;
            let victim_tag = self.lines[victim].tag.unwrap_or(line);
            self.owed += self.line_costs(victim_tag).1;
        }
        self.fills += 1;
        self.owed += self.line_costs(line).0;
        self.lines[victim] = CacheLine {
            tag: Some(line),
            dirty: false,
        };
        victim
    }

    /// Calls `f` for each line the access at `addr` of `len` bytes
    /// touches -- two of them for an unaligned access that straddles a
    /// line boundary.
    fn for_each_line(addr: u32, len: u32, mut f: impl FnMut(u32)) {
        let first = Self::line_base(addr);
        let last = Self::line_base(addr.wrapping_add(len.saturating_sub(1)));
        let mut line = first;
        loop {
            f(line);
            if line == last {
                break;
            }
            line = line.wrapping_add(Self::LINE_SIZE);
        }
    }

    /// Bills a data read: a hit costs nothing, a miss costs one line
    /// fill (plus the victim's writeback, if it was dirty).
    fn note_read(&mut self, addr: u32, len: u32) {
        self.reads += 1;
        if let Some(cost) = self.region_cost(addr)
            && !cost.cached
        {
            // A cache-inhibited class: one bus access, billed as such.
            // (An access straddling a line boundary is still one.)
            self.uncached_reads += 1;
            self.owed += cost.costs.read_line_clocks;
            return;
        }
        let uncached = self.lines.is_empty();
        let mut lines = Vec::new();
        Self::for_each_line(addr, len, |line| lines.push(line));
        for line in lines {
            if uncached {
                // No data cache (a 68020, or a part with none): every
                // read is a bus access, and there is nowhere to record
                // it.
                self.fills += 1;
                self.owed += self.line_costs(line).0;
            } else if self.find(line).is_some() {
                self.hits += 1;
            } else {
                self.fill(line);
            }
        }
    }

    /// Bills a data write, per [`Self::write_policy`]: write-through
    /// charges every store and never allocates; copyback charges
    /// nothing for a store that hits, allocates (reading the line in
    /// first, as the 68040 does) on one that misses, and leaves the
    /// bus cost to the eventual eviction in [`Self::fill`].
    fn note_write(&mut self, addr: u32, len: u32) {
        self.writes += 1;
        if let Some(cost) = self.region_cost(addr)
            && !cost.cached
        {
            // A cache-inhibited class: the store always reaches the bus,
            // whatever the part's write policy is.
            self.uncached_writes += 1;
            self.owed += cost.costs.write_clocks;
            return;
        }
        match self.write_policy {
            WritePolicy::WriteThrough => self.owed += self.line_costs(addr).1,
            WritePolicy::CopyBack => {
                if self.lines.is_empty() {
                    // Nothing to hold the store: it goes to the bus,
                    // like a write-through one.
                    self.owed += self.line_costs(addr).1;
                    return;
                }
                let mut lines = Vec::new();
                Self::for_each_line(addr, len, |line| lines.push(line));
                for line in lines {
                    let index = match self.find(line) {
                        Some(index) => index,
                        None => self.fill(line),
                    };
                    self.lines[index].dirty = true;
                }
            }
        }
    }

    /// Hands over the whole clocks accrued so far, keeping the
    /// fraction for the next call.
    fn take_whole_clocks(&mut self) -> u64 {
        let whole = self.owed.floor();
        self.owed -= whole;
        whole.max(0.0) as u64
    }

    /// Drops every resident line. Under copyback this is a *flush*, so
    /// every dirty line's writeback is charged -- which is the real
    /// cost of `CacheClearU` on a 68040 with a dirty cache, and the
    /// reason the RKRM quotes it as the expensive one.
    fn invalidate_all(&mut self) {
        for index in 0..self.lines.len() {
            if self.lines[index].dirty {
                self.evictions += 1;
                let tag = self.lines[index].tag.unwrap_or(0);
                self.owed += self.line_costs(tag).1;
            }
            self.lines[index] = CacheLine {
                tag: None,
                dirty: false,
            };
        }
    }
}

/// A direct-mapped instruction-cache hit/miss model for `--cache`
/// (issue #148) -- see [`FlatMemory::enable_icache`].
///
/// Tracks only which guest longwords are resident, never their
/// contents: a guest instruction fetch always reads real, current
/// memory regardless of cache state (see `crate::backend`'s
/// `AddressBus::read_immediate_word`/`read_immediate_long`, the only
/// callers of [`Self::access_span`]) -- this model exists purely to
/// drive the `m68k` crate's cache-hit/miss *timing* hooks
/// (`AddressBus::last_fetch_was_cached`/
/// `instruction_fetches_were_cached`), and has no bearing on
/// correctness.
///
/// Modeled the way Copperline's `src/cache.rs` is (cited as a design
/// reference in issue #148, GPL-3.0 so not shared code): one tag slot
/// per line (4 bytes by default), direct-mapped by `(line base /
/// line size) % lines.len()` unless [`FlatMemory::enable_fetch_stall`]
/// asked for a set-associative geometry.
///
/// Two simplifications, both deliberate (see the CLI's `--cache` flag
/// doc): a real `CACRF_EnableI` toggle (`crate::execmem`'s
/// `CacheControl`) is not modeled -- `--cache` is an unconditional
/// CLI-level choice for the whole run, not something a guest can turn
/// on or off at runtime -- and the instruction cache never snoops
/// data writes (matching real 68020/68030/68040/68060 hardware; that
/// asymmetry is exactly why `CacheClearU`/`CacheClearE` exist at all),
/// so only [`FlatMemory::invalidate_icache`] ever clears it.
struct IcacheModel {
    lines: Vec<Option<u32>>,
    line_size: u32,
    ways: usize,
    sets: usize,
    replacement: Replacement,
}

impl IcacheModel {
    /// One cache line per longword by default -- matches Copperline's
    /// model (see this type's doc) and is small enough that a 256-byte
    /// 68020/030 cache still gets 64 independent tag slots.
    const DEFAULT_LINE_SIZE: u32 = 4;

    /// `size_bytes` is the CLI's `--cache` sizing by `--cpu` (256 on
    /// 68020/68030, 4096 on 68040/68060); rounded down to a whole
    /// number of `line_size`-byte lines, at least one, arranged as
    /// `ways`-way sets (`ways == 1` is the direct-mapped default every
    /// existing `--cache` run uses).
    fn new(size_bytes: u32, line_size: u32, ways: usize) -> Self {
        let total = ((size_bytes / line_size) as usize).max(1);
        let ways = ways.clamp(1, total);
        Self {
            lines: vec![None; total],
            line_size,
            ways,
            sets: (total / ways).max(1),
            replacement: Replacement::default(),
        }
    }

    /// The base address of the line containing `addr`.
    fn line_base(&self, addr: u32) -> u32 {
        addr & !(self.line_size - 1)
    }

    /// Looks up the line covering `addr`, filling it in (recording a
    /// miss) if it wasn't already resident. Returns whether this was
    /// a hit.
    fn access(&mut self, addr: u32) -> bool {
        let base = self.line_base(addr);
        let first = (base / self.line_size) as usize % self.sets * self.ways;
        let set = &mut self.lines[first..first + self.ways];
        if set.contains(&Some(base)) {
            return true;
        }
        // Prefer an empty way.
        let victim = (set.iter().position(Option::is_none))
            .unwrap_or_else(|| self.replacement.select(self.ways));
        set[victim] = Some(base);
        false
    }

    /// As [`Self::access`], but for a fetch spanning `len` bytes from
    /// `addr` (a word or long immediate can straddle two lines when
    /// `addr` isn't line-aligned, e.g. a 4-byte fetch at a merely
    /// 2-byte-aligned PC). Returns how many of the lines the fetch
    /// touched were *not* resident (and so were just filled): `0` is a
    /// hit, and a real cache miss stalls the whole access regardless
    /// of which word within it was the one missing. Only ever called
    /// with `len` of 2 or 4 (a word or long instruction-stream read),
    /// so this always terminates in at most two [`Self::access`] calls.
    fn access_span(&mut self, addr: u32, len: u32) -> u32 {
        debug_assert!(
            len == 2 || len == 4,
            "instruction fetches are word/long only"
        );
        let last = self.line_base(addr.wrapping_add(len - 1));
        let mut fills = 0;
        let mut base = self.line_base(addr);
        loop {
            if !self.access(base) {
                fills += 1;
            }
            if base == last {
                break;
            }
            base = base.wrapping_add(self.line_size);
        }
        fills
    }

    fn invalidate_all(&mut self) {
        self.lines.fill(None);
    }
}

/// One block of RAM that does not touch the primary segment: a
/// [`FlatMemory`] "extra" segment (see its doc).
struct Segment {
    base: u32,
    bytes: Vec<u8>,
}

impl Segment {
    fn contains_span(&self, addr: u32, len: usize) -> bool {
        let off = u64::from(addr).wrapping_sub(u64::from(self.base));
        addr >= self.base && off + len as u64 <= self.bytes.len() as u64
    }
}

/// Guest RAM: a primary [`Vec<u8>`] mapped at address 0, plus
/// optional sparse "extra" segments at higher addresses (issue #332).
///
/// A plain [`FlatMemory::new`] is the primary segment alone, exactly
/// the single contiguous range this type always was, and every hot
/// access still starts with the same single bounds check against it.
/// [`FlatMemory::from_layout`] puts the RAM that runs contiguously from
/// address 0 (chip and whatever abuts it) in the primary segment and
/// each remaining region in its own extra segment, so a Zorro III
/// region at `$10000000` costs only its own size, not 256 MiB of
/// address space below it. Extra segments are consulted only after the
/// primary misses, so a layout with no gaps pays nothing for them.
/// Everything outside every segment is unmapped: reads give 0, writes
/// are dropped (see [`AddressSpace::read_u8`]).
///
/// The sanitizer shadow map has one segment per run of RAM (primary
/// and extra alike); [`FlatMemory::as_slice`] covers the primary
/// segment only.
pub struct FlatMemory {
    bytes: Vec<u8>,
    /// ANDed into every address a host-side access uses; see
    /// [`FlatMemory::set_address_mask`]. All ones (no masking) unless a
    /// 24-bit CPU is emulated.
    addr_mask: u32,
    /// RAM regions not contiguous with [`Self::bytes`], sorted by base,
    /// non-overlapping. Empty for the single-segment case.
    extra: Vec<Segment>,
    /// Indices into [`Self::extra`] of the segments that get the JIT's
    /// direct-memory windows: the largest first, at most
    /// [`m68k::MAX_FAST_MEM_REGIONS`]. Chosen once whenever `extra`
    /// changes, since the CPU asks for the windows on every batch.
    windows: Vec<usize>,
    /// Count of guest-CPU bus reads and writes, for the CLI's
    /// `--clock-mhz` report (see [`FlatMemory::access_counts`]).
    reads: u64,
    writes: u64,
    /// The optional sanitizer shadow map -- see this module's doc.
    /// Boxed so the common (disabled) case doesn't pay for
    /// [`ShadowMap`]'s own `Vec`/`HashMap` fields inline in every
    /// `FlatMemory`, and so `FlatMemory` stays cheap to move around
    /// (e.g. into a nested [`crate::dispatch::Runtime`]).
    shadow: Option<Box<ShadowMap>>,
    /// Store-intercepting ports (`--uae-debug`/`--emu68-debug`), empty by default; see
    /// [`StorePort`]. The disabled cost is one `is_empty` check per guest
    /// store.
    ports: Vec<Box<dyn StorePort>>,
    /// The modeled instruction cache (`--cache`, issue #148), if
    /// [`Self::enable_icache`] was called -- see [`IcacheModel`]'s doc.
    /// `None` (the default) preserves this runtime's pre-issue-#148
    /// behavior exactly: every instruction fetch reports as cached,
    /// matching [`m68k::AddressBus::last_fetch_was_cached`]'s own
    /// "cached by default" contract.
    icache: Option<IcacheModel>,
    /// The modeled data cache and memory latency (`--mem-wait`, issue
    /// #148), if [`Self::enable_mem_timing`] was called. `None` (the
    /// default) charges nothing, preserving the zero-wait-state
    /// timings every `--clock-mhz` run reported before this existed.
    /// Boxed for the same reason [`Self::shadow`] is: the disabled
    /// case shouldn't carry the model's `Vec` inline.
    mem_timing: Option<Box<MemTimingModel>>,
    /// Where each class of RAM is, when the memory came from a layout
    /// (`lo`, one past `hi`, class): what `--mem-wait` needs to bill chip
    /// and fast RAM differently. Empty for a plain [`Self::new`].
    region_spans: Vec<(u32, u64, RegionKind)>,
    /// See [`Self::set_misaligned_costs`].
    misaligned_read: MisalignedCost,
    misaligned_write: MisalignedCost,
    /// Clocks charged for misaligned accesses but not yet handed to the
    /// cycle total.
    misaligned_clocks: u64,
    /// Whether [`Self::mem_timing`] or the misaligned costs are set.
    timed: bool,
    /// Whether the most recent instruction-stream fetch hit
    /// [`Self::icache`] -- backs
    /// [`m68k::AddressBus::last_fetch_was_cached`] (via
    /// [`Self::icache_last_fetch_was_cached`]). `true` whenever
    /// `icache` is `None`, matching that method's documented default.
    icache_last_fetch_cached: bool,
    /// AND-accumulator over every instruction-stream fetch since the
    /// last [`Self::icache_begin_instruction_fetches`] call -- backs
    /// [`m68k::AddressBus::instruction_fetches_were_cached`] (via
    /// [`Self::icache_fetches_were_cached`]), consulted only by the
    /// 68020/68030 timing tables; see that method's doc.
    icache_fetches_cached_since_begin: bool,
    /// Clocks one instruction-cache line fill stalls the CPU
    /// (`--cache` with `--mem-wait` on a 68040 family part); `0.0`
    /// means fetch misses are not billed. See
    /// [`Self::enable_fetch_stall`].
    fetch_fill_clocks: f64,
    /// Fractional clocks owed from earlier fetches, carried so the
    /// fractional fill cost (32.6 on the A3640) isn't truncated away
    /// instruction by instruction.
    fetch_stall_frac: f64,
    /// Whole clocks stalled by the fetches since the current
    /// instruction's [`Self::icache_begin_instruction_fetches`].
    fetch_stall_since_begin: u32,
}

impl std::fmt::Debug for FlatMemory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FlatMemory")
            .field("ranges", &self.ranges())
            .field("sanitizer", &self.shadow.is_some())
            .field("store_ports", &self.ports.len())
            .field("icache_lines", &self.icache.as_ref().map(|c| c.lines.len()))
            .finish_non_exhaustive()
    }
}

impl FlatMemory {
    /// Creates a new zero-initialized [`FlatMemory`] of `size` bytes,
    /// with the sanitizer disabled (see [`Self::enable_sanitizer`]) and
    /// no instruction cache modeled (see [`Self::enable_icache`]).
    pub fn new(size: usize) -> Self {
        Self {
            bytes: vec![0u8; size],
            addr_mask: u32::MAX,
            extra: Vec::new(),
            windows: Vec::new(),
            reads: 0,
            writes: 0,
            shadow: None,
            ports: Vec::new(),
            icache: None,
            mem_timing: None,
            region_spans: Vec::new(),
            misaligned_read: MisalignedCost::default(),
            misaligned_write: MisalignedCost::default(),
            misaligned_clocks: 0,
            timed: false,
            icache_last_fetch_cached: true,
            icache_fetches_cached_since_begin: true,
            fetch_fill_clocks: 0.0,
            fetch_stall_frac: 0.0,
            fetch_stall_since_begin: 0,
        }
    }

    /// Sets the address mask of the emulated CPU's bus (issue #98's
    /// follow-up in #332): `0x00FF_FFFF` for a 68000/68010, whose 24-bit
    /// address bus ignores the top byte of every address, all ones for
    /// the 32-bit CPUs. Guest code running on the CPU is masked by the
    /// emulator itself, but this runtime's *native library handlers*
    /// dereference guest pointers on the CPU's behalf, so without this a
    /// pointer with stray high bits -- a classic 68000 trick, or just an
    /// uninitialised top byte -- works for real `dos.library` code and
    /// silently reads nothing here.
    ///
    /// Masks only memory accesses: a handler comparing a raw pointer
    /// against a table (`FreeMem` on a tagged pointer) still sees the raw
    /// value, as exec's own comparisons do on real hardware.
    pub fn set_address_mask(&mut self, mask: u32) {
        self.addr_mask = mask;
    }

    /// The mask set with [`Self::set_address_mask`].
    pub fn address_mask(&self) -> u32 {
        self.addr_mask
    }

    /// Builds RAM from a [`crate::memmap::MemoryLayout`]: the run of
    /// regions that touches address 0 contiguously becomes the primary
    /// segment, every other region its own extra segment.
    pub fn from_layout(layout: &crate::memmap::MemoryLayout) -> Self {
        let (primary_end, primary_regions) = layout.contiguous_prefix();
        let mut mem = Self::new(primary_end as usize);
        mem.extra = layout.regions()[primary_regions..]
            .iter()
            .map(|r| Segment {
                base: r.base,
                bytes: vec![0u8; r.size as usize],
            })
            .collect();
        mem.region_spans = layout
            .regions()
            .iter()
            .map(|r| (r.base, r.end(), r.kind))
            .collect();
        mem.choose_windows();
        mem
    }

    /// Maps an additional `size`-byte segment of memory at `base`, for
    /// something that is not RAM in the layout but needs bytes the guest
    /// can execute or read -- the `--uae-debug` trap's A-line opcode at
    /// `$F0FF60`, which on a real UAE machine sits in ROM space. Returns
    /// `false` (mapping nothing) if it would overlap anything already
    /// mapped. The new segment is plain memory to the CPU, but it is *not*
    /// RAM as far as the sanitizer is concerned: a segment mapped after
    /// [`Self::enable_sanitizer`] is never shadowed, so anything the guest
    /// allocates from must be part of the layout the memory was built
    /// from.
    pub fn map_segment(&mut self, base: u32, size: u32) -> bool {
        let end = u64::from(base) + u64::from(size);
        if size == 0 || end > 0x1_0000_0000 {
            return false;
        }
        let overlaps = self
            .ranges()
            .iter()
            .any(|&(b, e)| u64::from(base) < e && end > u64::from(b));
        if overlaps {
            return false;
        }
        self.extra.push(Segment {
            base,
            bytes: vec![0u8; size as usize],
        });
        self.extra.sort_by_key(|s| s.base);
        self.choose_windows();
        true
    }

    /// Sets [`Self::windows`] from the current extra segments; equal
    /// sizes keep their address order.
    fn choose_windows(&mut self) {
        let mut windows: Vec<usize> = (0..self.extra.len()).collect();
        windows.sort_by_key(|&i| std::cmp::Reverse(self.extra[i].bytes.len()));
        windows.truncate(m68k::MAX_FAST_MEM_REGIONS);
        self.windows = windows;
    }

    /// The `[base, end)` ranges of RAM, primary first, then extras in
    /// address order. `end` is a `u64` so a segment ending at the top
    /// of the 32-bit space doesn't wrap.
    pub fn ranges(&self) -> Vec<(u32, u64)> {
        let mut v = vec![(0u32, self.bytes.len() as u64)];
        v.extend(
            self.extra
                .iter()
                .map(|s| (s.base, u64::from(s.base) + s.bytes.len() as u64)),
        );
        v
    }

    /// The extra segments that get the JIT's additional direct-memory
    /// windows ([`Self::windows`]) as `(base, host pointer, len)`. The
    /// pointers stay valid while the segment exists: a segment's buffer
    /// is never resized, and moving the `Segment` in `extra` (when
    /// [`Self::map_segment`] adds one) does not move its buffer.
    pub(crate) fn window_segments_mut(&mut self) -> impl Iterator<Item = (u32, *mut u8, u32)> + '_ {
        debug_assert!(
            self.windows.iter().all(|&i| i < self.extra.len()),
            "windows chosen before the last change to extra"
        );
        let extra = &mut self.extra;
        self.windows.iter().map(move |&i| {
            let s = &mut extra[i];
            (s.base, s.bytes.as_mut_ptr(), s.bytes.len() as u32)
        })
    }

    /// The bytes backing `[addr, addr + len)` if that span lies wholly
    /// within one extra segment.
    fn extra_slice(&self, addr: u32, len: usize) -> Option<&[u8]> {
        let seg = self.extra.iter().find(|s| s.contains_span(addr, len))?;
        let off = (addr - seg.base) as usize;
        Some(&seg.bytes[off..off + len])
    }

    fn extra_slice_mut(&mut self, addr: u32, len: usize) -> Option<&mut [u8]> {
        let seg = self.extra.iter_mut().find(|s| s.contains_span(addr, len))?;
        let off = (addr - seg.base) as usize;
        Some(&mut seg.bytes[off..off + len])
    }

    /// One byte of RAM from any segment, `None` if unmapped. `addr + i`
    /// past the top of the 32-bit space is unmapped, not a wrap back to
    /// low memory (a stray pointer near -1 must not reach the vectors).
    ///
    /// With a narrower CPU bus (the 68000's 24 bits) the following bytes
    /// wrap within the bus instead: a long at `$FFFFFF` continues at
    /// `$000000`, as it does on the CPU.
    fn offset_addr(&self, addr: u32, i: u32) -> Option<u32> {
        if self.addr_mask == u32::MAX {
            addr.checked_add(i)
        } else {
            Some(addr.wrapping_add(i) & self.addr_mask)
        }
    }

    fn byte_at_offset(&self, addr: u32, i: u32) -> Option<u8> {
        self.byte_at(self.offset_addr(addr, i)?)
    }

    fn set_byte_at_offset(&mut self, addr: u32, i: u32, value: u8) {
        if let Some(a) = self.offset_addr(addr, i) {
            self.set_byte_at(a, value);
        }
    }

    /// One byte of RAM from any segment, `None` if unmapped.
    #[inline]
    fn byte_at(&self, addr: u32) -> Option<u8> {
        match self.bytes.get(addr as usize) {
            Some(b) => Some(*b),
            None => self.byte_at_cold(addr),
        }
    }

    /// [`Self::byte_at`] past the primary segment, out of line so the
    /// hot path (every bus access) stays as small as it was before extra
    /// segments existed.
    #[cold]
    #[inline(never)]
    fn byte_at_cold(&self, addr: u32) -> Option<u8> {
        self.extra_slice(addr, 1).map(|s| s[0])
    }

    #[inline]
    fn set_byte_at(&mut self, addr: u32, value: u8) {
        match self.bytes.get_mut(addr as usize) {
            Some(slot) => *slot = value,
            None => self.set_byte_at_cold(addr, value),
        }
    }

    #[cold]
    #[inline(never)]
    fn set_byte_at_cold(&mut self, addr: u32, value: u8) {
        if let Some(s) = self.extra_slice_mut(addr, 1) {
            s[0] = value;
        }
    }

    /// The accesses [`AddressSpace`]'s hot paths hand off when the span is
    /// not wholly inside the primary segment: an extra segment, a span
    /// straddling a gap or the top of a narrower bus, or unmapped space.
    /// Out of line (`#[cold]`) so the generic `run_batch` instantiation
    /// the `m68k` crate builds around this bus is not made bigger, and so
    /// slower, by code ordinary loops never run.
    // One helper per width, deliberately *not* a single const-generic
    // one: measured, sharing them cost the tight JIT loops 2-3% (the
    // generic instantiation changed how the hot callers compile), which
    // is exactly what moving this code out of line was meant to avoid.
    #[cold]
    #[inline(never)]
    fn read_u16_cold(&self, addr: u32) -> u16 {
        match self.extra_slice(addr, 2) {
            Some(s) => u16::from_be_bytes(s.try_into().unwrap()),
            None => {
                let hi = u16::from(self.byte_at_offset(addr, 0).unwrap_or(0));
                let lo = u16::from(self.byte_at_offset(addr, 1).unwrap_or(0));
                (hi << 8) | lo
            }
        }
    }

    #[cold]
    #[inline(never)]
    fn write_u16_cold(&mut self, addr: u32, value: u16) {
        match self.extra_slice_mut(addr, 2) {
            Some(s) => s.copy_from_slice(&value.to_be_bytes()),
            None => {
                self.set_byte_at_offset(addr, 0, (value >> 8) as u8);
                self.set_byte_at_offset(addr, 1, value as u8);
            }
        }
    }

    #[cold]
    #[inline(never)]
    fn read_u32_cold(&self, addr: u32) -> u32 {
        match self.extra_slice(addr, 4) {
            Some(s) => u32::from_be_bytes(s.try_into().unwrap()),
            None => {
                let mut value = 0u32;
                for i in 0..4u32 {
                    let byte = self.byte_at_offset(addr, i).unwrap_or(0);
                    value = (value << 8) | u32::from(byte);
                }
                value
            }
        }
    }

    #[cold]
    #[inline(never)]
    fn write_u32_cold(&mut self, addr: u32, value: u32) {
        match self.extra_slice_mut(addr, 4) {
            Some(s) => s.copy_from_slice(&value.to_be_bytes()),
            None => {
                for (i, byte) in value.to_be_bytes().into_iter().enumerate() {
                    self.set_byte_at_offset(addr, i as u32, byte);
                }
            }
        }
    }

    /// [`Self::peek_u16`]/[`Self::peek_u32`] past the primary segment: the
    /// bytes of a span wholly inside one extra segment, else 0.
    #[cold]
    #[inline(never)]
    fn peek_cold<const N: usize>(&self, addr: u32) -> u32 {
        // Byte by byte, each address wrapped as the bus wraps it (the top of a
        // 24-bit bus is followed by address 0); 0 unless every byte is mapped.
        (0..N as u32)
            .try_fold(0u32, |v, i| {
                self.byte_at_offset(addr, i)
                    .map(|b| (v << 8) | u32::from(b))
            })
            .unwrap_or(0)
    }

    /// Installs a [`StorePort`]; from now on guest CPU stores it claims
    /// are diverted to it, and [`m68k::AddressBus::fast_mem`] returns
    /// `None` (the JIT's raw-pointer stores would bypass the port --
    /// the same reason `--sanitize` disables it).
    pub fn add_store_port(&mut self, port: Box<dyn StorePort>) {
        self.ports.push(port);
    }

    /// Whether any [`StorePort`] is installed.
    pub fn has_store_ports(&self) -> bool {
        !self.ports.is_empty()
    }

    /// Offers a guest CPU store to the installed ports; `true` if one
    /// claimed (and consumed) it. Called only from the
    /// [`m68k::AddressBus`] impl.
    #[inline]
    pub(crate) fn intercept_store(&mut self, addr: u32, value: u32, size: StoreSize) -> bool {
        if self.ports.is_empty() {
            return false;
        }
        self.intercept_store_slow(addr, value, size)
    }

    fn intercept_store_slow(&mut self, addr: u32, value: u32, size: StoreSize) -> bool {
        let Some(idx) = self.ports.iter().position(|p| p.claims_store(addr, size)) else {
            return false;
        };
        // Taken out so the port can read the rest of `self` (it is handed
        // `&FlatMemory`); put back before returning.
        let mut ports = std::mem::take(&mut self.ports);
        ports[idx].store(&*self, addr, value, size);
        self.ports = ports;
        true
    }

    /// Returns a read-only view of the backing bytes.
    /// Guest-CPU bus accesses so far, as `(reads, writes)`.
    ///
    /// Counted in [`m68k::AddressBus`]'s impl (`crate::backend`), *not*
    /// in the [`crate::cpu::AddressSpace`] methods, which is the
    /// distinction that makes the number meaningful: this runtime's own
    /// native library handlers reach guest memory through `AddressSpace`
    /// directly, so their traffic is excluded and what remains is what
    /// the emulated CPU itself put on the bus.
    ///
    /// Only complete under `--clock-mhz`. On the default execution path
    /// the trace JIT reads and writes through the raw `fast_mem` pointer,
    /// bypassing the `AddressBus` methods entirely, so these counts see
    /// an arbitrary fraction of the real traffic -- the same reason no
    /// cycle count exists there either. The CLI reports them only
    /// alongside a cycle count, never on their own.
    pub fn access_counts(&self) -> (u64, u64) {
        (self.reads, self.writes)
    }

    /// Records one guest-CPU bus read of `len` bytes at `address`, and
    /// bills it against [`Self::mem_timing`] if `--mem-wait` is
    /// modeling memory latency. Called only from the
    /// [`m68k::AddressBus`] impl -- see [`FlatMemory::access_counts`].
    ///
    /// `address`/`len` describe the access only so the data-cache model
    /// can tell which line(s) it touches; the counter itself is
    /// per-access, as it always was.
    #[inline]
    pub(crate) fn count_read(&mut self, address: u32, len: u32) {
        self.reads = self.reads.wrapping_add(1);
        if self.timed {
            self.time_read(address, len);
        }
        if self.shadow.is_some() {
            self.check_guest_access(address, len, false);
        }
    }

    /// Not inlined, which keeps untimed accesses fast.
    #[inline(never)]
    fn time_read(&mut self, address: u32, len: u32) {
        if let Some(timing) = &mut self.mem_timing {
            timing.note_read(address, len);
        }
        self.misaligned_clocks += self.misaligned_read.clocks_for(address, len);
    }

    /// See [`Self::time_read`].
    #[inline(never)]
    fn time_write(&mut self, address: u32, len: u32) {
        if let Some(timing) = &mut self.mem_timing {
            timing.note_write(address, len);
        }
        self.misaligned_clocks += self.misaligned_write.clocks_for(address, len);
    }

    /// Hands a guest-CPU data access to the sanitizer's NULL/wild-pointer
    /// checks (issues #71/#72). Lives with [`Self::count_read`]/
    /// [`Self::count_write`] because those are called from exactly the
    /// places that mean "the emulated CPU put this on the bus" -- the
    /// [`m68k::AddressBus`] impl's data accessors, never an instruction
    /// fetch and never a native handler -- which is the distinction these
    /// checks need. Out of line so the per-access cost with no sanitizer
    /// is the one `is_some` test above.
    #[inline(never)]
    fn check_guest_access(&self, address: u32, len: u32, write: bool) {
        if let Some(shadow) = &self.shadow {
            shadow.check_guest_access(address, len as u8, write);
        }
    }

    /// The sanitizer's check for one guest-CPU store, for the bus impl to
    /// call *after* [`Self::intercept_store`] has declined it: a store a
    /// [`StorePort`] claims (the `--uae-debug`/`--emu68-debug` hooks sit
    /// at addresses no RAM backs) is a deliberate write to a device, not a
    /// wild pointer.
    #[inline]
    pub(crate) fn check_guest_store(&self, address: u32, len: u32) {
        if self.shadow.is_some() {
            self.check_guest_access(address, len, true);
        }
    }

    /// See [`ShadowMap::note_vector_fetch`]; called by the bus impl's
    /// `ipl_release_sample`.
    pub(crate) fn note_vector_fetch(&self) {
        if let Some(shadow) = &self.shadow {
            shadow.note_vector_fetch();
        }
    }

    /// Records one guest-CPU bus read that the `--mem-wait` model must
    /// *not* bill: an instruction-stream fetch. It still counts toward
    /// [`Self::access_counts`] exactly as it always did -- only the
    /// latency charge is skipped, for the reasons in
    /// [`Self::enable_mem_timing`]'s doc (the instruction cache's
    /// longword lines can't price a line fill, and the crate's 68040
    /// timing model ignores fetch residency anyway).
    #[inline]
    pub(crate) fn count_read_untimed(&mut self) {
        self.reads = self.reads.wrapping_add(1);
    }

    /// Records one guest-CPU bus write. See [`FlatMemory::count_read`].
    #[inline]
    pub(crate) fn count_write(&mut self, address: u32, len: u32) {
        self.writes = self.writes.wrapping_add(1);
        if self.timed {
            self.time_write(address, len);
        }
    }

    /// The primary segment's bytes only (all of RAM unless the layout
    /// has gaps -- see [`Self::ranges`]).
    pub fn as_slice(&self) -> &[u8] {
        &self.bytes
    }

    /// Returns a mutable view of the backing bytes.
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        &mut self.bytes
    }

    /// Reads a big-endian 16-bit value **without** consulting the
    /// sanitizer shadow map, returning `0` for an out-of-range address
    /// exactly as [`AddressSpace::read_u16`] does.
    ///
    /// This exists for the sanitizer's own use, and using it anywhere
    /// else would silently create a hole in the checking. The run loop
    /// has to look at the opcode word at `PC` before every instruction
    /// (to classify calls and returns for the shadow call stack, see
    /// `crate::m68kops`) and at the return-address slot the stack
    /// pointer points to. Those are the sanitizer *inspecting* guest
    /// memory on its own behalf, not the guest accessing it: routing
    /// them through the checked path would attribute the sanitizer's own
    /// reads to the guest -- inventing violations that never happened
    /// and, worse, healing `Uninit` bytes the guest has not actually
    /// written yet, which would mask real bugs.
    pub fn peek_u16(&self, addr: u32) -> u16 {
        let addr = addr & self.addr_mask;
        match self.bytes.get(addr as usize..addr as usize + 2) {
            Some(slice) => u16::from_be_bytes(slice.try_into().unwrap()),
            None => self.peek_cold::<2>(addr) as u16,
        }
    }

    /// Reads a big-endian 32-bit value without consulting the shadow
    /// map -- see [`Self::peek_u16`] for why this exists and why it must
    /// not be used outside the sanitizer.
    pub fn peek_u32(&self, addr: u32) -> u32 {
        let addr = addr & self.addr_mask;
        match self.bytes.get(addr as usize..addr as usize + 4) {
            Some(slice) => u32::from_be_bytes(slice.try_into().unwrap()),
            None => self.peek_cold::<4>(addr),
        }
    }

    /// Reads one byte without consulting the shadow map -- see
    /// [`Self::peek_u16`] for why this exists. Unlike `peek_u16`/
    /// `peek_u32`, not only for the sanitizer's own bookkeeping: also
    /// used by [`crate::execmem`]'s `CopyMem`/`CopyMemQuick` (issue
    /// #232), whose value-copy must not go through the checked path at
    /// all -- [`crate::sanitize::ShadowMap::copy_range`] is what gives
    /// the destination its correct final shadow state instead.
    pub fn peek_u8(&self, addr: u32) -> u8 {
        let addr = addr & self.addr_mask;
        self.byte_at(addr).unwrap_or(0)
    }

    /// Writes one byte without consulting the shadow map -- the write
    /// counterpart of [`Self::peek_u8`], for the same `CopyMem`/
    /// `CopyMemQuick` use. An ordinary checked write always promotes
    /// `Uninit` to `Valid`, which is exactly wrong for a copy: an
    /// `Uninit` source byte must stay `Uninit` at the destination (see
    /// [`crate::sanitize::ShadowMap::copy_range`]'s doc).
    pub fn poke_u8(&mut self, addr: u32, value: u8) {
        let addr = addr & self.addr_mask;
        self.set_byte_at(addr, value);
    }

    /// Installs a fresh [`ShadowMap`] sized to this memory's length, so
    /// every subsequent access is checked against it -- see this
    /// module's doc and the CLI's `--sanitize` flag.
    ///
    /// It's harmless to call this before or after
    /// [`crate::loader::load`] populates guest memory: the shadow map's
    /// default state is [`crate::sanitize::ShadowState::Valid`] (see
    /// that type's doc for why), so the program image being written
    /// through [`AddressSpace`] either before or after this call is
    /// checked against `Valid` bytes either way and never flags a
    /// violation. Enabling it right after construction (as the CLI
    /// does) is simply the more obvious place to put the call, not a
    /// correctness requirement.
    ///
    /// Also see [`crate::backend`]'s `AddressBus::fast_mem` impl: once
    /// this is called, `fast_mem` starts returning `None`, which is
    /// what forces the m68k crate's trace JIT off the raw-pointer fast
    /// path that would otherwise bypass every check installed here.
    pub fn enable_sanitizer(&mut self) {
        // One shadow segment per run of RAM (issue #332), so extra
        // segments -- slow, Zorro and CPU-board RAM -- are checked like
        // the primary one. Built once, from the segments that exist now:
        // a segment mapped later (`map_segment`, the `--uae-debug` trap
        // stub) is not RAM and stays unshadowed, so RAM must be mapped
        // *before* this is called. Each shadow segment is as large as the
        // RAM it covers, committed lazily where the platform zero-fills
        // pages on demand (as the RAM `Vec` itself is).
        let ranges: Vec<(u32, u64)> = self.ranges();
        self.shadow = Some(Box::new(ShadowMap::with_ranges(&ranges)));
    }

    /// The installed [`ShadowMap`], if [`Self::enable_sanitizer`] was
    /// called.
    pub fn shadow(&self) -> Option<&ShadowMap> {
        self.shadow.as_deref()
    }

    /// Mutable access to the installed [`ShadowMap`], if any -- for
    /// callers that mark ranges valid/uninit/unaddressable (heap
    /// allocators, stack-pointer tracking, ...) or that publish the
    /// current PC (the CPU run loop, see [`ShadowMap::set_current_pc`]'s
    /// doc).
    pub fn shadow_mut(&mut self) -> Option<&mut ShadowMap> {
        self.shadow.as_deref_mut()
    }

    /// Installs a modeled instruction cache (`--cache`, issue #148) of
    /// `size_bytes` -- see [`IcacheModel`]'s doc for the model itself
    /// and the CLI's `--cache` flag for how `size_bytes` is chosen per
    /// `--cpu`. Harmless to call before or after
    /// [`crate::loader::load`] populates memory, same reasoning as
    /// [`Self::enable_sanitizer`]'s doc: the model tracks addresses
    /// only, never cached *contents*, so there's nothing for load
    /// order to get wrong.
    pub fn enable_icache(&mut self, size_bytes: u32) {
        self.icache = Some(IcacheModel::new(
            size_bytes,
            IcacheModel::DEFAULT_LINE_SIZE,
            1,
        ));
    }

    /// Installs an instruction cache of `size_bytes`, `line_bytes` per
    /// line and `ways`-way set-associative, and bills each line
    /// fill `fill_clocks` through
    /// [`m68k::AddressBus::instruction_fetch_stall_cycles`] -- the hook
    /// the `m68k` crate added so a host can charge 68040 fetch stalls
    /// (benchmarking issue #158, upstream benletchford/m68k-rs#234/#248).
    ///
    /// Only meaningful on the 68040 family: the crate's other timing
    /// models select a cached or uncached table case from fetch
    /// residency themselves. The 68060 ignores the stall value; since
    /// m68k 0.19 the 68020 and 68030 add it as the wait states of a slow
    /// bus, which a line fill is not, so it is not installed for them.
    ///
    /// This exists beside [`Self::enable_icache`] instead of changing
    /// it because those models want [`IcacheModel`]'s 4-byte "lines" (a
    /// residency approximation), while pricing a *fill* needs the real
    /// 16-byte line -- charging 32.6 clocks per longword would
    /// overcharge a sequential fetch stream fourfold, the same error
    /// [`MemTimingModel`]'s line granularity exists to avoid.
    pub fn enable_fetch_stall(
        &mut self,
        size_bytes: u32,
        line_bytes: u32,
        ways: usize,
        fill_clocks: f64,
    ) {
        self.icache = Some(IcacheModel::new(size_bytes, line_bytes, ways));
        self.fetch_fill_clocks = fill_clocks;
    }

    /// The clocks each instruction-cache line fill is billed
    /// ([`Self::enable_fetch_stall`]); `0.0` when none is installed.
    pub fn fetch_fill_clocks(&self) -> f64 {
        self.fetch_fill_clocks
    }

    /// Installs the modeled data cache and memory latency
    /// (`--mem-wait`, issue #148): `dcache_bytes` of direct-mapped data
    /// cache (`0` for a part that has none), with a read line fill
    /// costing `read_line_clocks` and a write `write_clocks`. See
    /// [`MemTimingModel`]'s doc for the model and why the costs are
    /// per line rather than per access, and the CLI's `--mem-wait` for
    /// where the numbers come from.
    ///
    /// Charges data accesses only. Instruction-fetch misses are billed
    /// separately, by [`Self::enable_fetch_stall`] (68040 family, with
    /// `--cache`), because pricing a fill needs a real 16-byte line:
    /// [`IcacheModel`]'s default longword "lines" are a residency
    /// approximation, and pricing them as fills would overcharge a
    /// sequential fetch stream about fourfold (the exact error this
    /// model's line granularity exists to avoid). Every other part
    /// leaves fetch misses uncharged -- the crate's 020/030/060 timing
    /// models take residency themselves.
    ///
    /// Harmless before or after [`crate::loader::load`], same
    /// reasoning as [`Self::enable_icache`]: tags only, no contents.
    ///
    /// `costs` is a [`MemWaitCosts`] for all of memory, or a
    /// [`MemWaitModel`] that also costs some classes of RAM of their own
    /// (issue #580); the classes' addresses are those of the layout this
    /// memory was built from ([`Self::from_layout`]), so a plain
    /// [`Self::new`] has only the one cost.
    pub fn enable_mem_timing(&mut self, geometry: DcacheGeometry, costs: impl Into<MemWaitModel>) {
        self.mem_timing = Some(Box::new(MemTimingModel::new(
            geometry.bytes,
            geometry.ways,
            if geometry.copyback {
                WritePolicy::CopyBack
            } else {
                WritePolicy::WriteThrough
            },
            costs.into(),
            &self.region_spans,
        )));
        self.timed = true;
    }

    /// Charges misaligned data reads and writes, for `--clock-mhz`.
    pub(crate) fn set_misaligned_costs(&mut self, read: MisalignedCost, write: MisalignedCost) {
        self.misaligned_read = read;
        self.misaligned_write = write;
        self.timed |= read.clocks != 0 || write.clocks != 0;
    }

    /// Whole clocks charged by [`Self::enable_mem_timing`]'s model and
    /// for misaligned accesses since the last call, for
    /// `crate::backend`'s `run_via_cycles` to fold into the run's cycle
    /// total.
    pub(crate) fn take_mem_timing_clocks(&mut self) -> u64 {
        let misaligned = std::mem::take(&mut self.misaligned_clocks);
        match &mut self.mem_timing {
            Some(timing) => misaligned + timing.take_whole_clocks(),
            None => misaligned,
        }
    }

    /// `(data reads, read line fills, read hits, writes)` from the
    /// `--mem-wait` model, or `None` when none is installed -- for the
    /// CLI's exit report, so a run's hit rate is visible next to its
    /// cycle count (the number that says whether the working set fit).
    ///
    /// `reads` is per access; `fills`/`hits` are per *line*, so they
    /// need not sum to it (an unaligned access touching two lines
    /// counts once as a read and twice as a line). Reported separately
    /// rather than reconstructed, so the read count agrees with the
    /// per-access one on the line above it in the report.
    pub fn mem_timing_counts(&self) -> Option<MemTimingCounts> {
        self.mem_timing.as_ref().map(|t| MemTimingCounts {
            reads: t.reads,
            fills: t.fills,
            hits: t.hits,
            writes: t.writes,
            evictions: t.evictions,
            uncached_reads: t.uncached_reads,
            uncached_writes: t.uncached_writes,
        })
    }

    /// Records one instruction-stream fetch of `len` bytes at `addr`,
    /// updating [`Self::icache_last_fetch_was_cached`]'s state and
    /// ANDing into [`Self::icache_fetches_were_cached`]'s
    /// accumulator. Called only from `crate::backend`'s `AddressBus::
    /// read_immediate_word`/`read_immediate_long`. Always a hit when
    /// [`Self::icache`] is `None`, so `--cache`'s absence costs
    /// nothing and changes nothing.
    pub(crate) fn icache_note_instruction_fetch(&mut self, addr: u32, len: u32) {
        let fills = match &mut self.icache {
            Some(icache) => icache.access_span(addr, len),
            None => 0,
        };
        let hit = fills == 0;
        self.icache_last_fetch_cached = hit;
        self.icache_fetches_cached_since_begin &= hit;
        if fills > 0 && self.fetch_fill_clocks > 0.0 {
            let owed = self.fetch_stall_frac + f64::from(fills) * self.fetch_fill_clocks;
            let whole = owed.floor();
            self.fetch_stall_frac = owed - whole;
            self.fetch_stall_since_begin =
                self.fetch_stall_since_begin.saturating_add(whole as u32);
        }
    }

    /// See [`m68k::AddressBus::begin_instruction_fetches`].
    pub(crate) fn icache_begin_instruction_fetches(&mut self) {
        self.icache_fetches_cached_since_begin = true;
        self.fetch_stall_since_begin = 0;
    }

    /// See [`m68k::AddressBus::instruction_fetch_stall_cycles`].
    pub(crate) fn fetch_stall_cycles(&self) -> u32 {
        self.fetch_stall_since_begin
    }

    /// See [`m68k::AddressBus::last_fetch_was_cached`].
    pub(crate) fn icache_last_fetch_was_cached(&self) -> bool {
        self.icache_last_fetch_cached
    }

    /// See [`m68k::AddressBus::instruction_fetches_were_cached`].
    pub(crate) fn icache_fetches_were_cached(&self) -> bool {
        self.icache_fetches_cached_since_begin
    }
}

impl AddressSpace for FlatMemory {
    fn bus_access_counts(&self) -> (u64, u64) {
        self.access_counts()
    }

    fn mem_timing_counts(&self) -> Option<MemTimingCounts> {
        FlatMemory::mem_timing_counts(self)
    }

    fn len(&self) -> usize {
        self.bytes.len()
    }

    fn is_mapped(&self, addr: u32, len: u32) -> bool {
        let addr = addr & self.addr_mask;
        // A span that runs off the end of a narrower CPU bus continues at
        // address 0 (see `offset_addr`): check the two halves.
        let room = u64::from(self.addr_mask) + 1 - u64::from(addr);
        if self.addr_mask != u32::MAX && u64::from(len) > room {
            return self.is_mapped(addr, room as u32) && self.is_mapped(0, len - room as u32);
        }
        // The primary segment first: the common case, and one compare.
        u64::from(addr) + u64::from(len) <= self.bytes.len() as u64
            || self
                .extra
                .iter()
                .any(|s| s.contains_span(addr, len as usize))
    }

    fn invalidate_dcache(&mut self) {
        if let Some(timing) = &mut self.mem_timing {
            timing.invalidate_all();
        }
    }

    fn invalidate_icache(&mut self) {
        if let Some(icache) = &mut self.icache {
            icache.invalidate_all();
        }
    }

    fn read_u8(&self, addr: u32) -> u8 {
        let addr = addr & self.addr_mask;
        if let Some(shadow) = &self.shadow {
            shadow.check_read(addr, 1);
        }
        self.byte_at(addr).unwrap_or(0)
    }

    fn peek_u8(&self, addr: u32) -> u8 {
        Self::peek_u8(self, addr)
    }

    fn poke_u8(&mut self, addr: u32, value: u8) {
        Self::poke_u8(self, addr, value);
    }

    fn clear_fresh_block(&mut self, addr: u32, len: u32) {
        let addr = addr & self.addr_mask;
        if let Some(shadow) = &mut self.shadow {
            shadow.mark_valid(addr, len);
        }
    }

    fn write_u8(&mut self, addr: u32, value: u8) {
        let addr = addr & self.addr_mask;
        if let Some(shadow) = &mut self.shadow {
            shadow.check_write(addr, 1);
        }
        self.set_byte_at(addr, value);
    }

    // Overridden (rather than relying on the default trait methods'
    // byte-by-byte composition) so the common in-range case is a single
    // bounds check plus a native big-endian load/store, instead of two or
    // four separate bounds-checked `read_u8`/`write_u8` calls. This is a
    // hot path: every instruction fetch and most operand reads/writes go
    // through here.
    //
    // Each override below still checks/updates the sanitizer shadow map
    // (when installed) for *every* byte of the access, not just the
    // first -- a 2- or 4-byte access whose last byte lands in a
    // redzone is just as much a violation as one whose first byte
    // does, and delegating to `read_u8`/`write_u8` here (which would
    // get that for free) is exactly the fast path these overrides
    // exist to avoid. The shadow check itself is one `Option` check
    // per *access* (not per byte) before the byte-granular loop inside
    // `ShadowMap::check_read`/`check_write` -- see `memory.rs`'s module
    // doc.

    fn read_u16(&self, addr: u32) -> u16 {
        let addr = addr & self.addr_mask;
        if let Some(shadow) = &self.shadow {
            shadow.check_read(addr, 2);
        }
        let addr = addr as usize;
        match self.bytes.get(addr..addr + 2) {
            Some(slice) => u16::from_be_bytes(slice.try_into().unwrap()),
            None => self.read_u16_cold(addr as u32),
        }
    }

    fn write_u16(&mut self, addr: u32, value: u16) {
        let addr = addr & self.addr_mask;
        if let Some(shadow) = &mut self.shadow {
            shadow.check_write(addr, 2);
        }
        let addr = addr as usize;
        match self.bytes.get_mut(addr..addr + 2) {
            Some(slice) => slice.copy_from_slice(&value.to_be_bytes()),
            None => self.write_u16_cold(addr as u32, value),
        }
    }

    fn read_u32(&self, addr: u32) -> u32 {
        let addr = addr & self.addr_mask;
        if let Some(shadow) = &self.shadow {
            shadow.check_read(addr, 4);
        }
        let addr = addr as usize;
        match self.bytes.get(addr..addr + 4) {
            Some(slice) => u32::from_be_bytes(slice.try_into().unwrap()),
            None => self.read_u32_cold(addr as u32),
        }
    }

    fn write_u32(&mut self, addr: u32, value: u32) {
        let addr = addr & self.addr_mask;
        if let Some(shadow) = &mut self.shadow {
            shadow.check_write(addr, 4);
        }
        let addr = addr as usize;
        match self.bytes.get_mut(addr..addr + 4) {
            Some(slice) => slice.copy_from_slice(&value.to_be_bytes()),
            None => self.write_u32_cold(addr as u32, value),
        }
    }

    // These two forward to the inherent methods of the same name above.
    // Both spellings exist deliberately: the inherent ones keep working
    // for code holding a concrete `FlatMemory` without importing the
    // trait, while these make the shadow map reachable from the handler
    // code that is generic over `C::Memory: AddressSpace` (see the trait
    // methods' own docs). Inherent methods win name resolution on a
    // concrete `FlatMemory`, so the two can never disagree.

    fn shadow(&self) -> Option<&ShadowMap> {
        self.shadow.as_deref()
    }

    fn shadow_mut(&mut self) -> Option<&mut ShadowMap> {
        self.shadow.as_deref_mut()
    }
}

#[cfg(test)]
mod address_mask_tests {
    use super::*;

    #[test]
    fn a_24_bit_mask_aliases_the_top_byte_for_every_access_path() {
        let mut mem = FlatMemory::new(0x2000);
        mem.set_address_mask(0x00FF_FFFF);
        mem.write_u32(0x1000, 0x1122_3344);
        // The same bytes through addresses with stray top-byte bits.
        for tag in [0x0100_0000u32, 0xAB00_0000, 0xFF00_0000] {
            assert_eq!(mem.read_u32(tag | 0x1000), 0x1122_3344, "{tag:#X}");
            assert_eq!(mem.read_u16(tag | 0x1002), 0x3344);
            assert_eq!(mem.read_u8(tag | 0x1001), 0x22);
            assert_eq!(mem.peek_u32(tag | 0x1000), 0x1122_3344);
            assert_eq!(mem.peek_u16(tag | 0x1000), 0x1122);
            assert_eq!(mem.peek_u8(tag | 0x1003), 0x44);
            assert!(mem.is_mapped(tag | 0x1000, 4));
            assert!(!mem.is_mapped(tag | 0x2000, 4), "still past the end of RAM");
        }
        // Writes through a tagged address land at the real one.
        mem.write_u8(0xAB00_1010, 0x5A);
        mem.write_u16(0xAB00_1012, 0xBEEF);
        mem.write_u32(0xAB00_1014, 0xCAFE_F00D);
        mem.poke_u8(0xAB00_1018, 0x77);
        assert_eq!(mem.read_u8(0x1010), 0x5A);
        assert_eq!(mem.read_u16(0x1012), 0xBEEF);
        assert_eq!(mem.read_u32(0x1014), 0xCAFE_F00D);
        assert_eq!(mem.peek_u8(0x1018), 0x77);
    }

    #[test]
    fn multi_byte_accesses_wrap_at_the_top_of_a_24_bit_bus() {
        // 16 MiB of RAM: the last bytes of the bus are real memory.
        let mut mem = FlatMemory::new(0x100_0000);
        mem.set_address_mask(0x00FF_FFFF);
        mem.write_u8(0, 0xAA);
        mem.write_u8(1, 0xBB);
        mem.write_u8(0xFF_FFFE, 0x11);
        mem.write_u8(0xFF_FFFF, 0x22);
        // A long at $FFFFFE continues at $000000, as on the CPU.
        assert_eq!(mem.read_u32(0xFF_FFFE), 0x1122_AABB);
        assert_eq!(mem.read_u16(0xFF_FFFF), 0x22AA);
        mem.write_u32(0xFF_FFFE, 0xCAFE_BABE);
        assert_eq!(mem.read_u8(0xFF_FFFE), 0xCA);
        assert_eq!(mem.read_u8(0xFF_FFFF), 0xFE);
        assert_eq!(mem.read_u8(0), 0xBA);
        assert_eq!(mem.read_u8(1), 0xBE);
        // The sanitizer's unchecked peeks wrap the same way.
        assert_eq!(mem.peek_u32(0xFF_FFFE), 0xCAFE_BABE);
        assert_eq!(mem.peek_u16(0xFF_FFFF), 0xFEBA);
        assert!(
            mem.is_mapped(0xFF_FFFE, 4),
            "the span wraps onto mapped RAM"
        );
        assert!(
            mem.is_mapped(0xAB00_0000 | 0xFF_FFFF, 2),
            "tagged and wrapping"
        );
        // The same long on a 32-bit bus does not wrap into low memory.
        let mut flat = FlatMemory::new(0x100_0000);
        flat.write_u8(0, 0xAA);
        flat.write_u8(0xFF_FFFF, 0x22);
        assert_eq!(flat.read_u16(0xFF_FFFF), 0x2200, "reads past the end are 0");
        assert!(!flat.is_mapped(0xFF_FFFE, 4));
    }

    #[test]
    fn without_a_mask_the_top_byte_is_a_real_address_bit() {
        let mut mem = FlatMemory::new(0x2000);
        mem.write_u32(0x1000, 0x1122_3344);
        assert_eq!(mem.read_u32(0xAB00_1000), 0, "unmapped, not an alias");
        mem.write_u8(0xAB00_1000, 0xFF);
        assert_eq!(mem.read_u8(0x1000), 0x11, "and the write was dropped");
        assert!(!mem.is_mapped(0xAB00_1000, 1));
    }
}

#[cfg(test)]
mod layout_tests {
    use super::*;
    use crate::memmap::{MemoryLayout, MemoryRegion, RegionKind};

    const MIB: u32 = 0x10_0000;

    fn split_layout() -> MemoryLayout {
        MemoryLayout::new(vec![
            MemoryRegion::new(RegionKind::Chip, 0, 2 * MIB),
            MemoryRegion::new(RegionKind::Slow, 0xC0_0000, MIB),
            MemoryRegion::new(RegionKind::Zorro3, 0x1000_0000, 4 * MIB),
        ])
        .unwrap()
    }

    #[test]
    fn a_contiguous_layout_is_one_primary_segment_just_like_new() {
        let mem = FlatMemory::from_layout(&MemoryLayout::legacy_flat(16 * MIB));
        assert_eq!(mem.len(), 16 * MIB as usize);
        assert_eq!(mem.ranges(), vec![(0, 16 * u64::from(MIB))]);
        assert!(mem.extra.is_empty());
    }

    #[test]
    fn a_split_layout_keeps_only_the_zero_based_run_in_the_primary_segment() {
        let mem = FlatMemory::from_layout(&split_layout());
        assert_eq!(mem.len(), 2 * MIB as usize);
        assert_eq!(
            mem.ranges(),
            vec![
                (0, 2 * u64::from(MIB)),
                (0xC0_0000, 0xD0_0000),
                (0x1000_0000, 0x1040_0000),
            ]
        );
    }

    #[test]
    fn every_access_width_round_trips_in_an_extra_segment() {
        let mut mem = FlatMemory::from_layout(&split_layout());
        for base in [0xC0_0000u32, 0x1000_0000] {
            mem.write_u8(base, 0xAB);
            mem.write_u16(base + 2, 0xCDEF);
            mem.write_u32(base + 4, 0x0123_4567);
            assert_eq!(mem.read_u8(base), 0xAB);
            assert_eq!(mem.read_u16(base + 2), 0xCDEF);
            assert_eq!(mem.read_u32(base + 4), 0x0123_4567);
            // Big-endian, byte-wise.
            assert_eq!(mem.read_u8(base + 4), 0x01);
            assert_eq!(mem.read_u8(base + 7), 0x67);
            assert_eq!(mem.peek_u32(base + 4), 0x0123_4567);
            mem.poke_u8(base + 7, 0x99);
            assert_eq!(mem.peek_u8(base + 7), 0x99);
        }
        // Last word of a segment, no spill into the unmapped space after.
        mem.write_u32(0xCF_FFFC, 0xDEAD_BEEF);
        assert_eq!(mem.read_u32(0xCF_FFFC), 0xDEAD_BEEF);
    }

    #[test]
    fn unmapped_gaps_read_zero_and_drop_writes() {
        let mut mem = FlatMemory::from_layout(&split_layout());
        for addr in [0x20_0000u32, 0xB0_0000, 0xD0_0000, 0x5000_0000, 0xFFFF_FFFC] {
            mem.write_u32(addr, 0xFFFF_FFFF);
            assert_eq!(mem.read_u8(addr), 0, "{addr:#X}");
            assert_eq!(mem.read_u16(addr), 0, "{addr:#X}");
            assert_eq!(mem.read_u32(addr), 0, "{addr:#X}");
        }
    }

    #[test]
    fn map_segment_adds_memory_unless_it_overlaps_and_is_mapped_sees_all_segments() {
        let mut mem = FlatMemory::from_layout(&split_layout());
        assert!(!mem.is_mapped(0xF0_FF60, 2));
        assert!(mem.map_segment(0xF0_FF60, 2));
        assert!(mem.is_mapped(0xF0_FF60, 2));
        assert!(!mem.is_mapped(0xF0_FF60, 3), "one byte past the segment");
        mem.write_u16(0xF0_FF60, 0xA055);
        assert_eq!(mem.read_u16(0xF0_FF60), 0xA055);
        // Overlaps with RAM or an earlier mapping are refused.
        assert!(!mem.map_segment(0x1F_FFFF, 4));
        assert!(!mem.map_segment(0xF0_FF61, 2));
        assert!(!mem.map_segment(0xC0_0000, 0x1000));
        assert!(!mem.map_segment(0, 0));
        // The segments stay in address order for ranges().
        assert!(mem.ranges().windows(2).all(|w| w[0].0 < w[1].0));
    }

    #[test]
    fn an_access_at_the_top_of_the_address_space_does_not_wrap_to_low_memory() {
        let mut mem = FlatMemory::from_layout(&split_layout());
        mem.write_u32(0, 0x1122_3344);
        for addr in [0xFFFF_FFFEu32, 0xFFFF_FFFF] {
            mem.write_u32(addr, 0xFFFF_FFFF);
            mem.write_u16(addr, 0xFFFF);
            assert_eq!(mem.read_u32(addr), 0, "{addr:#X}");
            assert_eq!(mem.read_u16(addr), 0, "{addr:#X}");
        }
        assert_eq!(mem.read_u32(0), 0x1122_3344, "low memory untouched");
    }

    /// Issue #332: the shadow map covers every RAM segment, so the
    /// sanitizer finds heap bugs in slow/Zorro/CPU-board RAM exactly as
    /// it does in the primary segment -- a write one byte past an
    /// allocation, a read of freed memory, and a read of uninitialised
    /// bytes.
    #[test]
    fn the_sanitizer_checks_ram_in_extra_segments() {
        use crate::guestmem::GuestHeap;
        use crate::sanitize::ViolationKind;
        let layout = split_layout();
        let mut mem = FlatMemory::from_layout(&layout);
        mem.enable_sanitizer();
        mem.shadow_mut().unwrap().report_uninit = true;
        let mut heap = GuestHeap::with_layout(layout, 0x4000, u32::MAX);
        heap.set_redzone_size(16);
        // A block in the Zorro III segment (the highest-priority region).
        let a = heap.alloc_for(&mut mem, 32, 32, 0).unwrap();
        assert!(a >= 0x1000_0000, "allocated in the extra segment: {a:#X}");
        // What execmem::poison_allocation_edges does after an AllocMem:
        // the user bytes are uninitialised, the redzones off limits.
        let e = heap.extent_of_live_alloc(a).unwrap();
        let shadow = mem.shadow_mut().unwrap();
        shadow.mark_uninit(e.user_start, e.user_size);
        shadow.mark_unaddressable(
            e.block_start,
            e.user_start - e.block_start,
            crate::sanitize::PoisonReason::Redzone,
        );
        shadow.mark_unaddressable(
            e.user_start + e.user_size,
            e.block_end - (e.user_start + e.user_size),
            crate::sanitize::PoisonReason::Redzone,
        );

        mem.write_u8(a, 1); // in bounds: fine
        assert!(mem.shadow().unwrap().violations().is_empty());
        // One byte past the end lands in the trailing redzone.
        mem.write_u8(a + 32, 0xFF);
        let v = mem.shadow().unwrap().violations();
        assert_eq!(v.len(), 1, "{v:?}");
        assert_eq!(v[0].kind, ViolationKind::InvalidWrite);
        assert_eq!(v[0].addr, a + 32);
        // A read of a byte nothing ever wrote is an uninitialised read.
        let _ = mem.read_u8(a + 8);
        assert!(
            mem.shadow()
                .unwrap()
                .violations()
                .iter()
                .any(|v| v.kind == ViolationKind::UninitRead && v.addr == a + 8)
        );
    }

    /// RAM in extra segments is shadowed; an address in no segment (and
    /// the `--uae-debug` stub mapped after the shadow map was built) is
    /// not, and reads as valid rather than panicking.
    #[test]
    fn unshadowed_addresses_read_as_valid() {
        let mut mem = FlatMemory::from_layout(&split_layout());
        mem.enable_sanitizer();
        assert!(mem.map_segment(0xF0_FF60, 2));
        let shadow = mem.shadow().unwrap();
        assert_eq!(shadow.state(0xF0_FF60), crate::sanitize::ShadowState::Valid);
        assert_eq!(
            shadow.state(0x5000_0000),
            crate::sanitize::ShadowState::Valid
        );
        // Shadow covers the primary, slow and Zorro III segments.
        assert_eq!(shadow.len(), (2 + 1 + 4) * MIB as usize);
        mem.write_u8(0xF0_FF60, 7);
        assert_eq!(mem.read_u8(0xF0_FF60), 7);
        assert!(mem.shadow().unwrap().violations().is_empty());
    }

    #[test]
    fn an_access_straddling_the_end_of_a_segment_keeps_the_mapped_bytes() {
        let mut mem = FlatMemory::from_layout(&split_layout());
        // Segment ends at $CFFFFF; a long write at $CFFFFE has two
        // mapped bytes and two unmapped ones.
        mem.write_u32(0xCF_FFFE, 0x1122_3344);
        assert_eq!(mem.read_u8(0xCF_FFFE), 0x11);
        assert_eq!(mem.read_u8(0xCF_FFFF), 0x22);
        assert_eq!(mem.read_u32(0xCF_FFFE), 0x1122_0000);
        // Same across the primary segment's end.
        mem.write_u16(0x1F_FFFF, 0xAABB);
        assert_eq!(mem.read_u8(0x1F_FFFF), 0xAA);
        assert_eq!(mem.read_u8(0x20_0000), 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sanitize::PoisonReason;

    #[test]
    fn peek_bypasses_the_shadow_map_entirely() {
        // The sanitizer's own inspection of guest memory (opcode words,
        // return-address slots) must not be attributed to the guest --
        // see peek_u16's doc. Poison a range, peek it, and confirm
        // nothing was recorded and no Uninit byte was healed.
        let mut mem = FlatMemory::new(64);
        mem.enable_sanitizer();
        let shadow = mem.shadow_mut().unwrap();
        shadow.mark_unaddressable(0, 8, PoisonReason::Redzone);
        shadow.mark_uninit(8, 8);

        assert_eq!(mem.peek_u16(0), 0);
        assert_eq!(mem.peek_u32(8), 0);

        let shadow = mem.shadow().unwrap();
        assert_eq!(
            shadow.violation_count(),
            0,
            "peeking must never record a violation"
        );
        assert_eq!(
            shadow.state(8),
            crate::sanitize::ShadowState::Uninit,
            "peeking must not heal Uninit bytes the guest hasn't written"
        );
    }

    #[test]
    fn without_enable_sanitizer_shadow_is_none_and_fast_mem_stays_available() {
        let mem = FlatMemory::new(16);
        assert!(mem.shadow().is_none());
    }

    #[test]
    fn enable_sanitizer_installs_a_shadow_map_sized_to_memory_len() {
        let mut mem = FlatMemory::new(16);
        mem.enable_sanitizer();
        assert_eq!(mem.shadow().unwrap().len(), 16);
    }

    #[test]
    fn one_byte_redzone_read_through_flatmemory_is_a_violation() {
        let mut mem = FlatMemory::new(16);
        mem.enable_sanitizer();
        mem.shadow_mut()
            .unwrap()
            .mark_unaddressable(4, 1, PoisonReason::Redzone);

        let _ = mem.read_u8(4);

        assert_eq!(mem.shadow().unwrap().violation_count(), 1);
    }

    #[test]
    fn four_byte_write_straddling_into_a_redzone_is_a_violation_through_flatmemory() {
        let mut mem = FlatMemory::new(16);
        mem.enable_sanitizer();
        // Bytes 6,7 valid; 8,9 poisoned. A 4-byte write at addr 6 covers
        // both -- must be caught even though the access started clean.
        mem.shadow_mut()
            .unwrap()
            .mark_unaddressable(8, 2, PoisonReason::Redzone);

        mem.write_u32(6, 0xAABB_CCDD);

        // One violation, not one per straddled byte -- see
        // ShadowMap::check_write's doc on reporting once per access.
        assert_eq!(mem.shadow().unwrap().violation_count(), 1);
        // The write still proceeds (detector, not enforcer) -- see
        // crate::sanitize's module doc.
        assert_eq!(mem.read_u8(6), 0xAA);
        assert_eq!(mem.read_u8(7), 0xBB);
    }

    #[test]
    fn write_promotes_uninit_to_valid_through_flatmemory() {
        let mut mem = FlatMemory::new(16);
        mem.enable_sanitizer();
        mem.shadow_mut().unwrap().mark_uninit(0, 4);

        mem.write_u16(0, 0x1234);

        assert_eq!(
            mem.shadow().unwrap().state(0),
            crate::sanitize::ShadowState::Valid
        );
        assert_eq!(
            mem.shadow().unwrap().state(1),
            crate::sanitize::ShadowState::Valid
        );
        // Bytes 2,3 weren't part of the write, still Uninit.
        assert_eq!(
            mem.shadow().unwrap().state(2),
            crate::sanitize::ShadowState::Uninit
        );
    }

    #[test]
    fn u16_roundtrip_is_big_endian() {
        let mut mem = FlatMemory::new(16);
        mem.write_u16(0, 0x1234);
        // Big-endian: high byte first.
        assert_eq!(mem.read_u8(0), 0x12);
        assert_eq!(mem.read_u8(1), 0x34);
        assert_eq!(mem.read_u16(0), 0x1234);
    }

    #[test]
    fn u32_roundtrip_is_big_endian() {
        let mut mem = FlatMemory::new(16);
        mem.write_u32(4, 0xDEAD_BEEF);
        assert_eq!(mem.read_u8(4), 0xDE);
        assert_eq!(mem.read_u8(5), 0xAD);
        assert_eq!(mem.read_u8(6), 0xBE);
        assert_eq!(mem.read_u8(7), 0xEF);
        assert_eq!(mem.read_u32(4), 0xDEAD_BEEF);
    }

    #[test]
    fn out_of_range_read_returns_zero() {
        let mem = FlatMemory::new(4);
        assert_eq!(mem.read_u8(100), 0);
        assert_eq!(mem.read_u16(100), 0);
        assert_eq!(mem.read_u32(100), 0);
    }

    #[test]
    fn out_of_range_write_is_ignored() {
        let mut mem = FlatMemory::new(4);
        mem.write_u8(100, 0xFF);
        mem.write_u32(1000, 0xFFFF_FFFF);
        assert_eq!(mem.as_slice(), &[0, 0, 0, 0]);
    }

    #[test]
    fn straddling_out_of_range_write_partially_applies() {
        // A multi-byte access that starts in range but crosses the end
        // writes the in-range bytes and drops the rest.
        let mut mem = FlatMemory::new(4);
        mem.write_u32(2, 0xAABB_CCDD);
        assert_eq!(mem.read_u8(2), 0xAA);
        assert_eq!(mem.read_u8(3), 0xBB);
        // Bytes 4 and 5 don't exist; reading them back gives 0.
        assert_eq!(mem.read_u8(4), 0);
    }

    // --- MemTimingModel / --mem-wait (issue #148) ---

    /// The A3640 preset (see the CLI's `--mem-wait`): one read line
    /// fill, one write, in CPU clocks.
    const A3640_READ: f64 = 32.6;
    const A3640_WRITE: f64 = 9.2;

    #[test]
    fn without_enable_mem_timing_memory_is_free() {
        // The pre-issue-#148 default, preserved exactly: no model, no
        // charge, so every --clock-mhz number recorded before this
        // existed stays reproducible.
        let mut mem = FlatMemory::new(256);
        mem.count_read(0, 4);
        mem.count_write(128, 4);
        assert_eq!(mem.take_mem_timing_clocks(), 0);
        assert_eq!(mem.mem_timing_counts(), None);
    }

    // --- per-region costs (issue #580) ---

    const MIB: u32 = 1 << 20;

    /// Chip at 0, Zorro II fast at $200000 and Zorro III at $10000000,
    /// 1 MiB each, costed as `model` under `geometry`.
    fn region_memory(geometry: DcacheGeometry, model: MemWaitModel) -> FlatMemory {
        use crate::memmap::{MemoryLayout, MemoryRegion};
        let layout = MemoryLayout::new(vec![
            MemoryRegion::new(RegionKind::Chip, 0, MIB),
            MemoryRegion::new(RegionKind::Fast, 0x20_0000, MIB),
            MemoryRegion::new(RegionKind::Zorro3, 0x1000_0000, MIB),
        ])
        .expect("a valid layout");
        let mut mem = FlatMemory::from_layout(&layout);
        mem.enable_mem_timing(geometry, model);
        mem
    }

    const CACHE_4K: DcacheGeometry = DcacheGeometry {
        bytes: 4096,
        ways: 4,
        copyback: true,
    };

    fn fast_costs() -> MemWaitCosts {
        MemWaitCosts {
            read_line_clocks: 32.0,
            write_clocks: 8.0,
        }
    }

    fn inhibited(read: f64, write: f64) -> RegionCost {
        RegionCost {
            costs: MemWaitCosts {
                read_line_clocks: read,
                write_clocks: write,
            },
            cached: false,
        }
    }

    #[test]
    fn a_cache_inhibited_class_pays_every_access_not_every_line_580() {
        // Four longwords from one chip line cost four accesses, where the
        // same four from fast RAM share one line fill: chip RAM is not
        // in the data cache on real hardware.
        let model =
            MemWaitModel::uniform(fast_costs()).with_region(RegionKind::Chip, inhibited(10.0, 5.0));
        let mut mem = region_memory(CACHE_4K, model);
        for i in 0..4 {
            mem.count_read(i * 4, 4);
        }
        assert_eq!(mem.take_mem_timing_clocks(), 40, "four accesses of 10");
        for i in 0..4 {
            mem.count_read(0x20_0000 + i * 4, 4);
        }
        assert_eq!(mem.take_mem_timing_clocks(), 32, "one fill of 32");
        let c = mem.mem_timing_counts().expect("model installed");
        assert_eq!((c.reads, c.uncached_reads), (8, 4));
        assert_eq!((c.fills, c.hits), (1, 3), "only fast RAM is in the cache");
    }

    #[test]
    fn a_store_to_a_cache_inhibited_class_always_reaches_the_bus_580() {
        // Copyback would make the second store to a line free; a
        // cache-inhibited one is not copyback.
        let model =
            MemWaitModel::uniform(fast_costs()).with_region(RegionKind::Chip, inhibited(12.0, 5.0));
        let mut mem = region_memory(CACHE_4K, model);
        mem.count_write(0x100, 4);
        mem.count_write(0x100, 4);
        mem.count_write(0x100, 4);
        assert_eq!(
            mem.take_mem_timing_clocks(),
            15,
            "5 a store, none of the read's 12"
        );
        // The same two stores to fast RAM: allocate the line once, then
        // free, with the writeback still to come.
        mem.count_write(0x20_0100, 4);
        mem.count_write(0x20_0100, 4);
        assert_eq!(mem.take_mem_timing_clocks(), 32, "the allocating fill only");
        let c = mem.mem_timing_counts().expect("model installed");
        assert_eq!((c.writes, c.uncached_writes), (5, 3));
    }

    #[test]
    fn a_cached_class_pays_its_own_fill_and_its_victims_writeback_580() {
        // One line in the cache, so every new line evicts the last.
        let one_line = DcacheGeometry {
            bytes: 16,
            ways: 1,
            copyback: true,
        };
        let z3 = RegionCost {
            costs: MemWaitCosts {
                read_line_clocks: 100.0,
                write_clocks: 20.0,
            },
            cached: true,
        };
        let model = MemWaitModel::uniform(fast_costs()).with_region(RegionKind::Zorro3, z3);
        let mut mem = region_memory(one_line, model);
        // Dirty a Zorro II line (a fill at the base cost) ...
        mem.count_write(0x20_0000, 4);
        assert_eq!(mem.take_mem_timing_clocks(), 32);
        // ... then read a Zorro III one: the dirty line goes back to
        // Zorro II RAM (8), and the new one is filled at the Zorro III cost.
        mem.count_read(0x1000_0000, 4);
        assert_eq!(mem.take_mem_timing_clocks(), 8 + 100);
        // Dirty that Zorro III line, then read a Zorro II one: this time
        // the writeback is the Zorro III one.
        mem.count_write(0x1000_0000, 4);
        assert_eq!(mem.take_mem_timing_clocks(), 0, "already resident");
        mem.count_read(0x20_0000, 4);
        assert_eq!(mem.take_mem_timing_clocks(), 20 + 32);
    }

    #[test]
    fn memory_outside_every_costed_class_pays_the_base_cost_580() {
        // An address in no region at all (stubs, the trap table's own
        // addresses) and one in a class with no cost of its own.
        let model =
            MemWaitModel::uniform(fast_costs()).with_region(RegionKind::Chip, inhibited(10.0, 5.0));
        let mut mem = region_memory(CACHE_4K, model);
        mem.count_read(0x20_0000, 4); // Zorro II, no override
        mem.count_read(0x7000_0000, 4); // unmapped
        assert_eq!(mem.take_mem_timing_clocks(), 64);
    }

    #[test]
    fn a_plain_cost_is_exactly_what_it_was_before_there_were_classes_580() {
        // `MemWaitCosts` alone: chip is cached like everything else, so
        // existing invocations don't change.
        let mut mem = region_memory(CACHE_4K, fast_costs().into());
        for i in 0..4 {
            mem.count_read(i * 4, 4);
        }
        assert_eq!(mem.take_mem_timing_clocks(), 32);
        let c = mem.mem_timing_counts().expect("model installed");
        assert_eq!((c.uncached_reads, c.uncached_writes), (0, 0));
    }

    #[test]
    fn region_costs_need_a_layout_to_know_where_the_regions_are_580() {
        // A plain `FlatMemory::new` has no regions, so an override has
        // nothing to apply to and everything is the base cost.
        let model =
            MemWaitModel::uniform(fast_costs()).with_region(RegionKind::Chip, inhibited(10.0, 5.0));
        let mut mem = FlatMemory::new(4096);
        mem.enable_mem_timing(CACHE_4K, model);
        mem.count_read(0, 4);
        assert_eq!(mem.take_mem_timing_clocks(), 32);
    }

    #[test]
    fn a_class_with_no_data_cache_still_pays_per_access_580() {
        // A 68020 has no data cache: every read is a bus access anyway.
        let no_cache = DcacheGeometry {
            bytes: 0,
            ways: 1,
            copyback: false,
        };
        let model =
            MemWaitModel::uniform(fast_costs()).with_region(RegionKind::Chip, inhibited(10.0, 5.0));
        let mut mem = region_memory(no_cache, model);
        mem.count_read(0, 4);
        mem.count_read(4, 4);
        assert_eq!(mem.take_mem_timing_clocks(), 20, "chip: 10 an access");
        mem.count_read(0x20_0000, 4);
        mem.count_read(0x20_0004, 4);
        assert_eq!(mem.take_mem_timing_clocks(), 64, "fast: 32 a line touched");
    }

    #[test]
    fn a_sequential_walk_pays_one_line_fill_per_line_not_per_access() {
        // The property the whole model exists for, and the reason the
        // A3640 numbers can be used at all: they were measured with a
        // 16-byte stride (one fill per access), so billing them per
        // access would overcharge ordinary sequential code fourfold.
        // Four consecutive longwords share one 16-byte line.
        let mut mem = FlatMemory::new(4096);
        mem.enable_mem_timing(
            DcacheGeometry {
                bytes: 4096,
                ways: 1,
                copyback: false,
            },
            MemWaitCosts {
                read_line_clocks: A3640_READ,
                write_clocks: A3640_WRITE,
            },
        );
        for i in 0..4 {
            mem.count_read(i * 4, 4);
        }
        let c = mem.mem_timing_counts().expect("model installed");
        let (fills, hits) = (c.fills, c.hits);
        assert_eq!((fills, hits), (1, 3), "one fill, three hits in one line");
        assert_eq!(mem.take_mem_timing_clocks(), 32);
    }

    #[test]
    fn a_sixteen_byte_stride_walk_pays_a_fill_every_access() {
        // The probe's own access pattern: every read lands on a new
        // line, so every read is a full fill -- 4x the cost of the
        // sequential walk above over the same number of reads, which is
        // exactly the effect #148 wants visible in --clock-mhz.
        let mut mem = FlatMemory::new(4096);
        mem.enable_mem_timing(
            DcacheGeometry {
                bytes: 4096,
                ways: 1,
                copyback: false,
            },
            MemWaitCosts {
                read_line_clocks: A3640_READ,
                write_clocks: A3640_WRITE,
            },
        );
        for i in 0..4 {
            mem.count_read(i * 16, 4);
        }
        let c = mem.mem_timing_counts().expect("model installed");
        let (fills, hits) = (c.fills, c.hits);
        assert_eq!((fills, hits), (4, 0));
        assert_eq!(mem.take_mem_timing_clocks(), 130); // 4 * 32.6, less the kept fraction
    }

    #[test]
    fn fractional_clocks_accumulate_instead_of_truncating() {
        // 32.6 per fill: truncating each access to 32 would lose 1.8%
        // of a read-heavy run. Ten fills must bill 326, not 320.
        let mut mem = FlatMemory::new(4096);
        mem.enable_mem_timing(
            DcacheGeometry {
                bytes: 0,
                ways: 1,
                copyback: false,
            },
            MemWaitCosts {
                read_line_clocks: A3640_READ,
                write_clocks: A3640_WRITE,
            },
        );
        let mut charged = 0;
        for i in 0..10 {
            mem.count_read(i * 16, 4);
            charged += mem.take_mem_timing_clocks();
        }
        assert_eq!(charged, 326);
    }

    #[test]
    fn a_zero_sized_data_cache_misses_every_read() {
        // --cpu 68020 (and 68000/68010): no data cache on the real
        // part, so every data read is a bus access. Not "modeling
        // disabled" -- the charge still applies.
        let mut mem = FlatMemory::new(256);
        mem.enable_mem_timing(
            DcacheGeometry {
                bytes: 0,
                ways: 1,
                copyback: false,
            },
            MemWaitCosts {
                read_line_clocks: A3640_READ,
                write_clocks: A3640_WRITE,
            },
        );
        mem.count_read(0, 4);
        mem.count_read(0, 4);
        let c = mem.mem_timing_counts().expect("model installed");
        let (fills, hits) = (c.fills, c.hits);
        assert_eq!((fills, hits), (2, 0), "no cache to hit in");
    }

    #[test]
    fn writes_are_write_through_and_do_not_allocate() {
        // Every write reaches memory and is charged; residency is
        // untouched, so reading the same address afterwards still
        // misses. See MemTimingModel's doc for why write-through is
        // enough for timing.
        let mut mem = FlatMemory::new(4096);
        mem.enable_mem_timing(
            DcacheGeometry {
                bytes: 4096,
                ways: 1,
                copyback: false,
            },
            MemWaitCosts {
                read_line_clocks: A3640_READ,
                write_clocks: A3640_WRITE,
            },
        );
        mem.count_write(64, 4);
        mem.count_write(64, 4);
        let c = mem.mem_timing_counts().expect("model installed");
        let (fills, hits, writes) = (c.fills, c.hits, c.writes);
        assert_eq!((fills, hits, writes), (0, 0, 2));
        assert_eq!(mem.take_mem_timing_clocks(), 18); // 2 * 9.2

        mem.count_read(64, 4);
        let c = mem.mem_timing_counts().expect("model installed");
        let (fills, hits) = (c.fills, c.hits);
        assert_eq!((fills, hits), (1, 0), "a written line was not allocated");
    }

    #[test]
    fn an_unaligned_read_spanning_two_lines_pays_both() {
        let mut mem = FlatMemory::new(4096);
        mem.enable_mem_timing(
            DcacheGeometry {
                bytes: 4096,
                ways: 1,
                copyback: false,
            },
            MemWaitCosts {
                read_line_clocks: A3640_READ,
                write_clocks: A3640_WRITE,
            },
        );
        mem.count_read(14, 4); // bytes 14..18: lines 0 and 16
        let c = mem.mem_timing_counts().expect("model installed");
        let (fills, hits) = (c.fills, c.hits);
        assert_eq!((fills, hits), (2, 0));
    }

    #[test]
    fn a_working_set_larger_than_the_cache_thrashes_a_direct_mapped_one() {
        // The effect #148 is for: the same loop costs nothing when its
        // working set fits and a fill per access when it doesn't. A
        // 64-byte cache is 4 lines; touching 8 distinct lines in a loop
        // evicts every one before it comes round again.
        let mut mem = FlatMemory::new(4096);
        mem.enable_mem_timing(
            DcacheGeometry {
                bytes: 64,
                ways: 1,
                copyback: false,
            },
            MemWaitCosts {
                read_line_clocks: A3640_READ,
                write_clocks: A3640_WRITE,
            },
        );
        for _pass in 0..3 {
            for line in 0..8 {
                mem.count_read(line * 16, 4);
            }
        }
        let c = mem.mem_timing_counts().expect("model installed");
        let (fills, hits) = (c.fills, c.hits);
        assert_eq!(
            (fills, hits),
            (24, 0),
            "every access evicted by the next pass"
        );

        // The same loop over a working set that *does* fit: one fill
        // per line, then hits for the rest of the run.
        let mut fits = FlatMemory::new(4096);
        fits.enable_mem_timing(
            DcacheGeometry {
                bytes: 64,
                ways: 1,
                copyback: false,
            },
            MemWaitCosts {
                read_line_clocks: A3640_READ,
                write_clocks: A3640_WRITE,
            },
        );
        for _pass in 0..3 {
            for line in 0..4 {
                fits.count_read(line * 16, 4);
            }
        }
        let c = fits.mem_timing_counts().expect("model installed");
        let (fills, hits) = (c.fills, c.hits);
        assert_eq!((fills, hits), (4, 8));
    }

    #[test]
    fn instruction_fetches_are_not_charged() {
        // enable_mem_timing alone bills data accesses only; fetch
        // misses are billed by enable_fetch_stall (issue #158), not
        // here. Fetches still count as bus reads, as they always did.
        let mut mem = FlatMemory::new(4096);
        mem.enable_mem_timing(
            DcacheGeometry {
                bytes: 4096,
                ways: 1,
                copyback: false,
            },
            MemWaitCosts {
                read_line_clocks: A3640_READ,
                write_clocks: A3640_WRITE,
            },
        );
        mem.count_read_untimed();
        mem.count_read_untimed();
        assert_eq!(mem.take_mem_timing_clocks(), 0);
        assert_eq!(
            mem.mem_timing_counts().map(|c| (c.fills, c.hits, c.reads)),
            Some((0, 0, 0))
        );
        assert_eq!(mem.access_counts(), (2, 0));
    }

    #[test]
    fn invalidate_dcache_flushes_the_data_cache() {
        let mut mem = FlatMemory::new(4096);
        mem.enable_mem_timing(
            DcacheGeometry {
                bytes: 4096,
                ways: 1,
                copyback: false,
            },
            MemWaitCosts {
                read_line_clocks: A3640_READ,
                write_clocks: A3640_WRITE,
            },
        );
        mem.count_read(0, 4);
        mem.count_read(0, 4);
        assert_eq!(mem.mem_timing_counts().map(|c| c.hits), Some(1), "one hit");

        AddressSpace::invalidate_dcache(&mut mem);
        mem.count_read(0, 4);
        let c = mem.mem_timing_counts().expect("model installed");
        let (fills, hits) = (c.fills, c.hits);
        assert_eq!((fills, hits), (2, 1), "flushed, so the line refills");
    }

    #[test]
    fn the_two_caches_are_invalidated_independently() {
        // `CacheClearE`'s CACRF_ClearI/CACRF_ClearD name the caches
        // separately, and a guest that clears one means one: clearing
        // the instruction cache after building code must not throw away
        // data residency (that would silently change --clock-mhz
        // timings), nor the reverse.
        let mut mem = FlatMemory::new(4096);
        mem.enable_icache(16);
        mem.enable_mem_timing(
            DcacheGeometry {
                bytes: 4096,
                ways: 1,
                copyback: false,
            },
            MemWaitCosts {
                read_line_clocks: A3640_READ,
                write_clocks: A3640_WRITE,
            },
        );
        mem.icache_note_instruction_fetch(0, 2);
        mem.count_read(0, 4);

        AddressSpace::invalidate_icache(&mut mem);
        mem.count_read(0, 4);
        let c = mem.mem_timing_counts().expect("model installed");
        let (fills, hits) = (c.fills, c.hits);
        assert_eq!(
            (fills, hits),
            (1, 1),
            "an instruction-cache clear must leave data lines resident"
        );

        // Re-warm the instruction line the clear above dropped, then
        // clear the *data* cache and check the fetch still hits.
        mem.icache_note_instruction_fetch(0, 2);
        AddressSpace::invalidate_dcache(&mut mem);
        mem.icache_note_instruction_fetch(0, 2);
        assert!(
            mem.icache_last_fetch_was_cached(),
            "a data-cache clear must leave instruction lines resident"
        );
    }

    /// A 68040-shaped data cache: 4 KiB, 4-way (64 sets), copyback.
    fn mem_040(mem: &mut FlatMemory) {
        mem.enable_mem_timing(
            DcacheGeometry {
                bytes: 4096,
                ways: 4,
                copyback: true,
            },
            MemWaitCosts {
                read_line_clocks: A3640_READ,
                write_clocks: A3640_WRITE,
            },
        );
    }

    #[test]
    fn four_ways_absorb_the_aliasing_that_thrashes_a_direct_mapped_cache() {
        // The finding behind set-associativity (codewiz, benchmarking
        // #286 against Benchwork): two addresses that map to the same
        // set evict each other in a direct-mapped cache, inventing
        // misses a real 4-way part never has -- enough noise (4.5% on
        // Dhrystone between builds with identical access counts) to
        // swamp the compiler effects the flag exists to measure.
        //
        // Two addresses exactly one cache-size apart share a set in
        // both models; only the 4-way one can hold both.
        const STRIDE: u32 = 4096; // one whole cache
        let mut direct = FlatMemory::new(0x2_0000);
        direct.enable_mem_timing(
            DcacheGeometry {
                bytes: 4096,
                ways: 1,
                copyback: false,
            },
            MemWaitCosts {
                read_line_clocks: A3640_READ,
                write_clocks: A3640_WRITE,
            },
        );
        let mut four_way = FlatMemory::new(0x2_0000);
        mem_040(&mut four_way);

        for _ in 0..10 {
            for mem in [&mut direct, &mut four_way] {
                mem.count_read(0, 4);
                mem.count_read(STRIDE, 4);
            }
        }

        let d = direct.mem_timing_counts().expect("installed");
        let f = four_way.mem_timing_counts().expect("installed");
        assert_eq!(
            (d.fills, d.hits),
            (20, 0),
            "direct-mapped: the two lines evict each other every time"
        );
        assert_eq!(
            (f.fills, f.hits),
            (2, 18),
            "4-way: both lines live in different ways of the same set"
        );
    }

    #[test]
    fn any_line_of_a_set_can_be_replaced_but_not_twice_in_a_row() {
        const STRIDE: u32 = 4096;
        let mut mem = FlatMemory::new(0x2_0000);
        mem_040(&mut mem);
        for i in 0..4 {
            mem.count_read(i * STRIDE, 4); // fills ways 0..4
        }

        let set = |mem: &FlatMemory| {
            let timing = mem.mem_timing.as_ref().expect("installed");
            std::array::from_fn(|way| timing.lines[way].tag)
        };
        let mut replaced = [false; 4];
        let mut last = None;
        for i in 4..24 {
            let before: [_; 4] = set(&mem);
            mem.count_read(i * STRIDE, 4);
            let after = set(&mem);
            let changed: Vec<_> = (0..4).filter(|&way| after[way] != before[way]).collect();
            assert_eq!(changed.len(), 1);
            assert_ne!(last, Some(changed[0]));
            last = Some(changed[0]);
            replaced[changed[0]] = true;
        }
        assert_eq!(replaced, [true; 4]);
    }

    #[test]
    fn copyback_stores_that_hit_cost_nothing_on_the_bus() {
        // What AmigaOS actually runs on a 68040 (68040.library sets
        // fast RAM copyback). Billing every store at bus rate
        // overcharged store-heavy code badly enough to flip the sign
        // of an A/B comparison -- sha512 swung from 5% faster to 8%
        // slower between two GCC builds depending only on this.
        let mut mem = FlatMemory::new(0x2_0000);
        mem_040(&mut mem);
        mem.count_read(0, 4); // warm the line: one fill
        let after_fill = mem.take_mem_timing_clocks();
        assert_eq!(after_fill, 32, "the read line fill");

        for _ in 0..100 {
            mem.count_write(0, 4);
        }
        assert_eq!(
            mem.take_mem_timing_clocks(),
            0,
            "100 stores into a resident line must not touch the bus"
        );
        let counts = mem.mem_timing_counts().expect("installed");
        assert_eq!((counts.writes, counts.evictions), (100, 0));
    }

    #[test]
    fn copyback_pays_once_when_the_dirty_line_is_evicted() {
        // The bus cost of a copyback store arrives later, as a single
        // 16-byte burst, when the line is replaced.
        const STRIDE: u32 = 4096;
        let mut mem = FlatMemory::new(0x2_0000);
        mem_040(&mut mem);
        mem.count_write(0, 4); // write-allocate: fill, then dirty
        let _ = mem.take_mem_timing_clocks();
        assert_eq!(
            mem.mem_timing_counts().map(|c| (c.fills, c.evictions)),
            Some((1, 0)),
            "a store miss allocates by reading the line in, as the 040 does"
        );

        // Fill the other three ways, then replace lines until the dirty
        // one is out.
        for i in 1..24 {
            mem.count_read(i * STRIDE, 4);
        }
        let counts = mem.mem_timing_counts().expect("installed");
        assert_eq!(counts.evictions, 1, "the dirty line's writeback");
    }

    #[test]
    fn write_through_charges_every_store_and_never_allocates() {
        // The 68030, which has no copyback mode at all.
        let mut mem = FlatMemory::new(0x2_0000);
        mem.enable_mem_timing(
            DcacheGeometry {
                bytes: 256,
                ways: 1,
                copyback: false,
            },
            MemWaitCosts {
                read_line_clocks: A3640_READ,
                write_clocks: A3640_WRITE,
            },
        );
        for _ in 0..10 {
            mem.count_write(0, 4);
        }
        let counts = mem.mem_timing_counts().expect("installed");
        assert_eq!(
            (counts.fills, counts.evictions),
            (0, 0),
            "write-through neither allocates nor holds dirty data"
        );
        assert_eq!(mem.take_mem_timing_clocks(), 92, "10 stores x 9.2 clocks");
    }

    #[test]
    fn flushing_a_dirty_copyback_cache_pays_for_the_writebacks() {
        // CacheClearU on a 68040 with a dirty cache is the expensive
        // one precisely because every dirty line has to go out.
        let mut mem = FlatMemory::new(0x2_0000);
        mem_040(&mut mem);
        for i in 0..4 {
            mem.count_write(i * 64, 4); // four separate lines, all dirty
        }
        let _ = mem.take_mem_timing_clocks();
        AddressSpace::invalidate_dcache(&mut mem);
        assert_eq!(
            mem.mem_timing_counts().map(|c| c.evictions),
            Some(4),
            "every dirty line is written back by the flush"
        );
        // 4 x 9.2 = 36.8, plus the 0.4 carried over from the four
        // 32.6-clock fills above (130.4, of which 130 was taken) --
        // the fractional carry at work.
        assert_eq!(
            mem.take_mem_timing_clocks(),
            37,
            "4 writebacks x 9.2, plus carry"
        );
    }

    // --- fetch-stall billing (issue #158) ---

    #[test]
    fn a_fetch_miss_stalls_one_line_fill_and_a_hit_in_the_same_line_stalls_nothing() {
        let mut mem = FlatMemory::new(256);
        mem.enable_fetch_stall(64, 16, 1, 10.0);

        mem.icache_begin_instruction_fetches();
        mem.icache_note_instruction_fetch(0, 2);
        assert_eq!(mem.fetch_stall_cycles(), 10, "cold 16-byte line: one fill");

        // The next instruction's word is in the line just filled -- the
        // 4-byte "lines" of plain --cache would have charged this again.
        mem.icache_begin_instruction_fetches();
        mem.icache_note_instruction_fetch(8, 2);
        assert_eq!(mem.fetch_stall_cycles(), 0);
    }

    #[test]
    fn an_immediate_straddling_two_lines_pays_for_both_when_cold() {
        let mut mem = FlatMemory::new(256);
        mem.enable_fetch_stall(64, 16, 1, 10.0);
        mem.icache_begin_instruction_fetches();
        mem.icache_note_instruction_fetch(14, 4); // bytes 14..18: two lines
        assert_eq!(mem.fetch_stall_cycles(), 20);
    }

    #[test]
    fn the_stall_accumulates_across_one_instructions_fetches_and_resets_at_the_next() {
        let mut mem = FlatMemory::new(256);
        mem.enable_fetch_stall(64, 16, 1, 10.0);
        mem.icache_begin_instruction_fetches();
        mem.icache_note_instruction_fetch(0, 2);
        mem.icache_note_instruction_fetch(16, 2);
        assert_eq!(mem.fetch_stall_cycles(), 20);
        mem.icache_begin_instruction_fetches();
        assert_eq!(mem.fetch_stall_cycles(), 0);
    }

    #[test]
    fn a_fractional_fill_cost_is_carried_not_truncated() {
        // 32.6 clocks a fill (the A3640 preset): ten fills must total
        // 326, not ten times the truncated 32.
        let mut mem = FlatMemory::new(4096);
        mem.enable_fetch_stall(4096, 16, 1, 32.6);
        let mut total = 0;
        for line in 0..10u32 {
            mem.icache_begin_instruction_fetches();
            mem.icache_note_instruction_fetch(line * 16, 2);
            total += mem.fetch_stall_cycles();
        }
        assert_eq!(total, 326);
    }

    #[test]
    fn without_a_fill_cost_a_miss_stalls_nothing() {
        let mut mem = FlatMemory::new(256);
        mem.enable_icache(64);
        mem.icache_begin_instruction_fetches();
        mem.icache_note_instruction_fetch(0, 2);
        assert_eq!(mem.fetch_stall_cycles(), 0);
    }

    #[test]
    fn a_set_associative_cache_holds_lines_a_direct_mapped_one_would_conflict_on() {
        // 4 lines of 16 bytes. Direct-mapped: lines 0 and 64 collide.
        // 4-way (one set): both stay resident.
        let conflict = |ways| {
            let mut mem = FlatMemory::new(256);
            mem.enable_fetch_stall(64, 16, ways, 1.0);
            let mut stalled = 0;
            for _ in 0..4 {
                for addr in [0u32, 64] {
                    mem.icache_begin_instruction_fetches();
                    mem.icache_note_instruction_fetch(addr, 2);
                    stalled += mem.fetch_stall_cycles();
                }
            }
            stalled
        };
        assert_eq!(conflict(1), 8, "direct-mapped: every access misses");
        assert_eq!(conflict(4), 2, "4-way: only the two cold fills");
    }

    // --- IcacheModel / --cache (issue #148) ---

    #[test]
    fn without_enable_icache_every_fetch_is_a_free_hit() {
        // The pre-issue-#148 default, preserved: no model installed at
        // all means `icache_note_instruction_fetch` always reports a
        // hit, matching `m68k::AddressBus::last_fetch_was_cached`'s own
        // documented "cached by default" contract.
        let mut mem = FlatMemory::new(64);
        mem.icache_note_instruction_fetch(0, 2);
        assert!(mem.icache_last_fetch_was_cached());
        mem.icache_note_instruction_fetch(1000, 2);
        assert!(mem.icache_last_fetch_was_cached());
    }

    #[test]
    fn enable_icache_first_fetch_of_a_line_is_a_miss_second_is_a_hit() {
        let mut mem = FlatMemory::new(64);
        mem.enable_icache(16); // 4 lines of 4 bytes each

        mem.icache_note_instruction_fetch(0, 2);
        assert!(!mem.icache_last_fetch_was_cached(), "cold line");

        mem.icache_note_instruction_fetch(0, 2);
        assert!(
            mem.icache_last_fetch_was_cached(),
            "same line, now resident"
        );
    }

    #[test]
    fn enable_icache_direct_mapped_aliasing_evicts_the_other_line() {
        // A 16-byte cache (4 lines) direct-mapped by (line base / 4) %
        // 4: addresses 0 and 16 both land in index 0, so touching 16
        // evicts 0's line, and touching 0 again is a fresh miss.
        let mut mem = FlatMemory::new(64);
        mem.enable_icache(16);

        mem.icache_note_instruction_fetch(0, 2);
        mem.icache_note_instruction_fetch(0, 2);
        assert!(mem.icache_last_fetch_was_cached(), "warmed up");

        mem.icache_note_instruction_fetch(16, 2);
        assert!(!mem.icache_last_fetch_was_cached(), "aliases index 0, cold");

        mem.icache_note_instruction_fetch(0, 2);
        assert!(
            !mem.icache_last_fetch_was_cached(),
            "evicted by the access to 16"
        );
    }

    #[test]
    fn icache_fills_the_empty_ways_of_a_set_before_it_replaces_a_line() {
        let mut icache = IcacheModel::new(64, 16, 4); // a single set
        let lines = [0x00, 0x10, 0x20, 0x30];
        for line in lines {
            assert!(!icache.access(line));
        }
        for line in lines {
            assert!(icache.access(line));
        }

        assert!(!icache.access(0x40));
        assert!(icache.access(0x40));
        let kept = lines
            .iter()
            .filter(|&&line| icache.lines.contains(&Some(line)));
        assert_eq!(kept.count(), 3);
    }

    #[test]
    fn enable_icache_a_fetch_spanning_two_lines_hits_only_if_both_are_resident() {
        // A 4-byte fetch at a merely 2-byte-aligned address straddles
        // two 4-byte lines (here: lines at 0 and 4). `access` fills a
        // line as a side effect of even a missed access (real cache
        // behavior: a miss still ends with the line resident), so this
        // warms exactly one line by hand before ever touching the
        // straddling range, to keep the two lines' residency apart.
        let mut mem = FlatMemory::new(64);
        mem.enable_icache(4096); // plenty of lines, no aliasing in play

        // Warm only the first line (address 0..4), leaving the second
        // (4..8) untouched.
        mem.icache_note_instruction_fetch(0, 2);
        assert!(!mem.icache_last_fetch_was_cached(), "cold start");

        mem.icache_note_instruction_fetch(2, 4);
        assert!(
            !mem.icache_last_fetch_was_cached(),
            "first line resident, second still cold -- a miss overall"
        );
        // That access also filled the second line as a side effect of
        // the miss (same as any real cache), so a repeat is now a hit.
        mem.icache_note_instruction_fetch(2, 4);
        assert!(
            mem.icache_last_fetch_was_cached(),
            "both lines now resident"
        );
    }

    #[test]
    fn icache_begin_instruction_fetches_resets_the_and_accumulator() {
        let mut mem = FlatMemory::new(64);
        mem.enable_icache(16);

        mem.icache_begin_instruction_fetches();
        mem.icache_note_instruction_fetch(0, 2); // cold -> miss
        assert!(
            !mem.icache_fetches_were_cached(),
            "one miss in the sequence taints the whole instruction"
        );

        // A later instruction, now that address 0 is resident, should
        // start a fresh (true) accumulator rather than carrying the
        // earlier miss forward.
        mem.icache_begin_instruction_fetches();
        mem.icache_note_instruction_fetch(0, 2); // now a hit
        assert!(mem.icache_fetches_were_cached());
    }

    #[test]
    fn icache_fetches_were_cached_defaults_to_last_fetch_was_cached_without_a_begin_call() {
        // Matches `m68k::AddressBus::instruction_fetches_were_cached`'s
        // own documented default -- callers that never call
        // `begin_instruction_fetches` still get a sensible answer.
        let mut mem = FlatMemory::new(64);
        mem.enable_icache(16);
        mem.icache_note_instruction_fetch(0, 2);
        assert_eq!(
            mem.icache_fetches_were_cached(),
            mem.icache_last_fetch_was_cached()
        );
    }

    #[test]
    fn invalidate_icache_undoes_every_prior_fetch() {
        let mut mem = FlatMemory::new(64);
        mem.enable_icache(16);
        mem.icache_note_instruction_fetch(0, 2);
        mem.icache_note_instruction_fetch(0, 2);
        assert!(mem.icache_last_fetch_was_cached(), "warmed up");

        AddressSpace::invalidate_icache(&mut mem);

        mem.icache_note_instruction_fetch(0, 2);
        assert!(
            !mem.icache_last_fetch_was_cached(),
            "invalidate_icache must evict everything"
        );
    }

    #[test]
    fn invalidate_icache_without_enable_icache_is_a_harmless_no_op() {
        let mut mem = FlatMemory::new(64);
        AddressSpace::invalidate_icache(&mut mem); // must not panic
        mem.icache_note_instruction_fetch(0, 2);
        assert!(
            mem.icache_last_fetch_was_cached(),
            "still the free-hit default"
        );
    }
}
