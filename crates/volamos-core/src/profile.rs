//! Execution profile and coverage collection (issue #456).
//!
//! volamos has the pieces of a profiler -- emulated cycle counts
//! (`--clock-mhz`), symbols and source lines from the debug hunks
//! ([`crate::loader`]), and a model of the call stack ([`crate::sanitize`]) --
//! and this module is what joins the first and last: a [`Profiler`] sees
//! every instruction the guest executes, with its cost, and keeps
//!
//! - **self cost per instruction address** (instructions executed, and
//!   cycles under `--clock-mhz`): which is both `--coverage`'s "this
//!   address ran N times" and, summed over a function's addresses,
//!   `--profile`'s self cost;
//! - **call frames**: what each `JSR`/`BSR` entered, and what it cost
//!   in all by the time it returned, for inclusive cost and the call graph.
//!
//! It knows nothing about symbols or source lines. Addresses are what it
//! records, and `crates/volamos/src/profile_out.rs` turns them into names
//! and lines when the run is over, from the loader's tables.
//!
//! # How the call stack is followed
//!
//! A `JSR`/`BSR` to ordinary guest code opens a frame, noting the stack
//! pointer just after the return address was pushed and the running totals.
//! An `RTS`/`RTD`/`RTR` closes every frame whose stack slot it has popped:
//! a frame is open while the stack pointer is at or below its slot, so a
//! return that skips frames -- a `longjmp`-style unwind, or a function that
//! pops its caller's frame by hand -- closes them all rather than leaving
//! them to be charged for the rest of the run. Going by the stack pointer,
//! not by the return address, also keeps it right for a guest that
//! pushes a return address and `RTS`es to a different place.
//!
//! A call into the library jump table is not a frame: the host services it
//! in no emulated time and returns for the guest, so there is nothing for an
//! `RTS` to close. [`Profiler::native_calls`] counts those by target.
//!
//! Inclusive cost is not added twice for recursion: a frame whose function
//! is already open further down the stack adds to its call-graph edge but
//! not to the function's own inclusive total, as callgrind does.
//!
//! # Samples
//!
//! With [`Profiler::enable_sampling`] it also takes a sample every so many
//! emulated cycles, as a sampling profiler would: the address of the
//! instruction that was running at that moment, and the return addresses of
//! the open calls, innermost first, so that a sampling profiler's tools can
//! read the run (`--geiger-profile`). The instruction that spans a sample's
//! moment is the one sampled, so a long instruction is sampled as often as
//! its cycles say, and the samples' shares converge on the exact costs.
//! Nothing is sampled without a cycle count, which is `--clock-mhz`.
//!
//! # What it does not follow
//!
//! One call stack is kept for the whole run. Tasks created with
//! `CreateNewProc` switch on the same CPU, so their calls and returns
//! interleave in it: the stack-pointer rule above keeps each frame closing
//! at its own return, but a profile of a multitasking guest mixes the tasks'
//! inclusive costs. An exception or `RTE` is not a call or a return here.

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};

use crate::m68kops::ControlFlowOp;

/// A cheap hasher for the guest addresses this module keys its tables by.
/// The standard one is built to resist hostile keys, which these are not,
/// and every instruction of a profiled run goes through one of the tables
/// (a multiply and a rotate per key against SipHash's rounds).
#[derive(Default, Clone, Copy)]
pub struct AddrHasher(u64);

impl Hasher for AddrHasher {
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.write_u64(u64::from(b));
        }
    }

    fn write_u32(&mut self, n: u32) {
        self.write_u64(u64::from(n));
    }

    fn write_u64(&mut self, n: u64) {
        self.0 = (self.0.rotate_left(5) ^ n).wrapping_mul(0x517c_c1b7_2722_0a95);
    }

    fn finish(&self) -> u64 {
        self.0
    }
}

/// A [`HashMap`] keyed by guest addresses, hashed with [`AddrHasher`].
pub type AddrMap<K, V> = HashMap<K, V, BuildHasherDefault<AddrHasher>>;

/// What an instruction, or a run of them, cost.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Cost {
    pub instructions: u64,
    /// Emulated cycles: only counted under `--clock-mhz`, `0` otherwise.
    pub cycles: u64,
}

impl Cost {
    fn add(&mut self, other: Cost) {
        self.instructions += other.instructions;
        self.cycles += other.cycles;
    }

    fn since(self, earlier: Cost) -> Cost {
        Cost {
            instructions: self.instructions.saturating_sub(earlier.instructions),
            cycles: self.cycles.saturating_sub(earlier.cycles),
        }
    }
}

/// One edge of the call graph: `caller` entered `callee` `calls` times and
/// spent `inclusive` inside it, callees included.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Edge {
    pub calls: u64,
    pub inclusive: Cost,
}

/// A function as the call graph knows it: how often it was entered, and
/// what its calls cost all told (recursion counted once).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Function {
    pub calls: u64,
    pub inclusive: Cost,
}

/// A call that has not returned yet.
#[derive(Debug, Clone, Copy)]
struct Frame {
    /// The address the call went to: the function's identity.
    entry: u32,
    /// The function the call was made from, and the address of the call
    /// instruction itself.
    caller: u32,
    site: u32,
    /// The stack pointer just after the call pushed its return address.
    sp: u32,
    /// The running total when the call was made.
    start: Cost,
    /// The address the call returns to: what the call pushed.
    ret: u32,
}

/// One sample of the run: see [`Profiler::enable_sampling`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sample {
    /// The instruction that was running.
    pub pc: u32,
    /// Emulated cycles from the start of the run to this sample.
    pub cycle: u64,
    /// The call chain at the time, an index into [`Profiler::chains`].
    pub chain: u32,
}

/// The most samples kept. A run past it carries on being counted
/// ([`Profiler::sampled`]) and is reported as truncated.
pub const MAX_SAMPLES: usize = 8_000_000;

/// The call chains a run's samples are taken in, each once, innermost
/// return address first, and the samples.
#[derive(Debug, Default)]
struct Sampling {
    /// Cycles between samples; the next is at `next`.
    period: u64,
    next: u64,
    samples: Vec<Sample>,
    /// Samples taken, kept or not.
    taken: u64,
    chains: Vec<Vec<u32>>,
    chain_ids: std::collections::HashMap<Vec<u32>, u32>,
}

/// Collects what `--profile` and `--coverage` report. See the module docs.
#[derive(Debug, Default)]
pub struct Profiler {
    /// Self cost of each instruction address executed.
    by_pc: AddrMap<u32, Cost>,
    /// Calls and inclusive cost per entry address.
    functions: AddrMap<u32, Function>,
    /// Calls and inclusive cost per `(caller entry, call site, callee
    /// entry)`: the site keeps the call graph able to say which line made
    /// a call.
    edges: AddrMap<(u32, u32, u32), Edge>,
    /// Library calls per jump-table address.
    native: AddrMap<u32, u64>,
    stack: Vec<Frame>,
    /// How many open frames each function has, so a recursive call is
    /// found without scanning the stack.
    open: AddrMap<u32, u32>,
    /// Everything executed so far.
    total: Cost,
    /// Where the program starts: the "function" the outermost code is in.
    root: u32,
    /// Samples, when asked for: see [`Self::enable_sampling`].
    sampling: Option<Box<Sampling>>,
}

impl Profiler {
    /// A profiler for a program that starts at `root`.
    pub fn new(root: u32) -> Self {
        Self {
            root,
            ..Self::default()
        }
    }

    /// Takes a sample every `period_cycles` emulated cycles from now on.
    /// Needs the cycle count of `--clock-mhz`: without one nothing is
    /// sampled. A period of 0 is taken as 1.
    pub fn enable_sampling(&mut self, period_cycles: u64) {
        let period = period_cycles.max(1);
        self.sampling = Some(Box::new(Sampling {
            period,
            next: period,
            ..Sampling::default()
        }));
    }

    /// Records one executed instruction at `pc`.
    ///
    /// `op` is what the instruction was, from [`crate::m68kops::classify`] on
    /// its opcode before it ran; `new_pc` and `sp` the program counter and
    /// stack pointer after it; `cost` its instructions (1) and cycles.
    /// `native` says a call went into the library jump table, and `ret` is
    /// what a call pushed, the address it returns to (0 for anything else).
    #[allow(clippy::too_many_arguments)]
    pub fn instruction(
        &mut self,
        pc: u32,
        cost: Cost,
        op: ControlFlowOp,
        new_pc: u32,
        sp: u32,
        native: bool,
        ret: u32,
    ) {
        self.total.add(cost);
        // Out of line, and only when a sample is due: this runs for every
        // instruction of a profiled run.
        if self
            .sampling
            .as_deref()
            .is_some_and(|s| s.next <= self.total.cycles)
        {
            self.sample(pc);
        }
        self.by_pc.entry(pc).or_default().add(cost);
        match op {
            ControlFlowOp::Jsr | ControlFlowOp::Bsr if native => {
                *self.native.entry(new_pc).or_default() += 1;
            }
            ControlFlowOp::Jsr | ControlFlowOp::Bsr => {
                let caller = self.current();
                self.functions.entry(new_pc).or_default().calls += 1;
                self.edges.entry((caller, pc, new_pc)).or_default().calls += 1;
                *self.open.entry(new_pc).or_default() += 1;
                self.stack.push(Frame {
                    entry: new_pc,
                    caller,
                    site: pc,
                    sp,
                    start: self.total,
                    ret,
                });
            }
            ControlFlowOp::Rts | ControlFlowOp::Rtd | ControlFlowOp::Rtr => {
                // The slot was at `sp - 4` (more for an RTD's operand, less
                // for none): a frame is closed once the stack has risen
                // above where its return address was kept.
                while let Some(frame) = self.stack.last()
                    && sp > frame.sp
                {
                    self.close_top();
                }
            }
            _ => {}
        }
    }

    /// Takes the samples that fall inside the instruction at `pc`, which has
    /// just been added to the total: those whose moment lies in the cycles it
    /// took. The calls open are the ones open as it started.
    #[inline(never)]
    fn sample(&mut self, pc: u32) {
        let Some(sampling) = self.sampling.as_deref_mut() else {
            return;
        };
        let now = self.total.cycles;
        let chain: Vec<u32> = self.stack.iter().rev().map(|f| f.ret).collect();
        let id = match sampling.chain_ids.get(&chain) {
            Some(&id) => id,
            None => {
                let id = sampling.chains.len() as u32;
                sampling.chains.push(chain.clone());
                sampling.chain_ids.insert(chain, id);
                id
            }
        };
        while sampling.next <= now {
            sampling.taken += 1;
            if sampling.samples.len() < MAX_SAMPLES {
                sampling.samples.push(Sample {
                    pc,
                    cycle: sampling.next,
                    chain: id,
                });
            }
            sampling.next += sampling.period;
        }
    }

    /// The function the code now running belongs to: the innermost open
    /// call's, or the program's start.
    fn current(&self) -> u32 {
        self.stack.last().map_or(self.root, |f| f.entry)
    }

    /// Closes the innermost call, charging what it cost to the call graph.
    fn close_top(&mut self) {
        let Some(frame) = self.stack.pop() else {
            return;
        };
        let inclusive = self.total.since(frame.start);
        self.edges
            .entry((frame.caller, frame.site, frame.entry))
            .or_default()
            .inclusive
            .add(inclusive);
        // Recursion: only the outermost open call of a function counts.
        let open = self.open.entry(frame.entry).or_default();
        *open -= 1;
        if *open == 0 {
            self.functions
                .entry(frame.entry)
                .or_default()
                .inclusive
                .add(inclusive);
        }
    }

    /// Closes every call still open, as the program ends with them: the exit
    /// stub is reached by a return that closes `main`, but a guest that
    /// `exit()`s from deep inside a call leaves the rest open.
    pub fn finish(&mut self) {
        while !self.stack.is_empty() {
            self.close_top();
        }
    }

    /// Self cost of every instruction address executed.
    pub fn by_pc(&self) -> &AddrMap<u32, Cost> {
        &self.by_pc
    }

    /// Calls and inclusive cost of every function entered by a call.
    pub fn functions(&self) -> &AddrMap<u32, Function> {
        &self.functions
    }

    /// The call graph's edges, by `(caller entry, call site, callee entry)`.
    pub fn edges(&self) -> &AddrMap<(u32, u32, u32), Edge> {
        &self.edges
    }

    /// How many library calls went to each jump-table address.
    pub fn native_calls(&self) -> &AddrMap<u32, u64> {
        &self.native
    }

    /// The samples taken, in order, if [`Self::enable_sampling`] was called.
    pub fn samples(&self) -> &[Sample] {
        self.sampling.as_deref().map_or(&[], |s| &s.samples)
    }

    /// How many samples were taken, including any past [`MAX_SAMPLES`].
    pub fn sampled(&self) -> u64 {
        self.sampling.as_deref().map_or(0, |s| s.taken)
    }

    /// The call chains the samples refer to: return addresses, innermost
    /// first.
    pub fn chains(&self) -> &[Vec<u32>] {
        self.sampling.as_deref().map_or(&[], |s| &s.chains)
    }

    /// The cycles between samples, if sampling.
    pub fn sample_period(&self) -> Option<u64> {
        self.sampling.as_deref().map(|s| s.period)
    }

    /// Everything executed.
    pub fn total(&self) -> Cost {
        self.total
    }

    /// Where the program started.
    pub fn root(&self) -> u32 {
        self.root
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONE: Cost = Cost {
        instructions: 1,
        cycles: 4,
    };

    /// `main` at 0x1000 calls `f` at 0x2000 twice; `f` calls `g` at 0x3000.
    /// Stack slots: main's frame at 0xFFC; f's at 0xFF8.
    fn run(p: &mut Profiler) {
        for _ in 0..2 {
            // main: bsr f ; f: bsr g ; g: (2 instructions) ; rts ; f: nop ; rts
            p.instruction(0x1000, ONE, ControlFlowOp::Bsr, 0x2000, 0xFFC, false, 0);
            p.instruction(0x2000, ONE, ControlFlowOp::Bsr, 0x3000, 0xFF8, false, 0);
            p.instruction(0x3000, ONE, ControlFlowOp::Other, 0x3002, 0xFF8, false, 0);
            p.instruction(0x3002, ONE, ControlFlowOp::Rts, 0x2002, 0xFFC, false, 0);
            p.instruction(0x2002, ONE, ControlFlowOp::Rts, 0x1002, 0x1000, false, 0);
        }
        p.finish();
    }

    #[test]
    fn self_cost_is_kept_per_instruction_address() {
        let mut p = Profiler::new(0x1000);
        run(&mut p);
        assert_eq!(p.by_pc()[&0x3000].instructions, 2);
        assert_eq!(p.by_pc()[&0x3000].cycles, 8);
        assert_eq!(p.total().instructions, 10);
    }

    #[test]
    fn inclusive_cost_covers_the_callees() {
        let mut p = Profiler::new(0x1000);
        run(&mut p);
        let f = p.functions()[&0x2000];
        assert_eq!(f.calls, 2);
        // f's call: bsr g (counted when f's frame is open), g's two
        // instructions, f's return: the bsr in main is before f's frame.
        // Per call: f.bsr + g.other + g.rts + f.rts = 4.
        assert_eq!(f.inclusive.instructions, 8);
        let g = p.functions()[&0x3000];
        assert_eq!(g.calls, 2);
        assert_eq!(g.inclusive.instructions, 4);
        assert_eq!(p.edges()[&(0x1000, 0x1000, 0x2000)].calls, 2);
        assert_eq!(p.edges()[&(0x2000, 0x2000, 0x3000)].calls, 2);
    }

    #[test]
    fn a_library_call_is_counted_and_opens_no_frame() {
        let mut p = Profiler::new(0x1000);
        p.instruction(0x1000, ONE, ControlFlowOp::Jsr, 0x0A00, 0xFFC, true, 0);
        p.instruction(0x1004, ONE, ControlFlowOp::Rts, 0x9000, 0x1000, false, 0);
        assert_eq!(p.native_calls()[&0x0A00], 1);
        assert!(p.functions().is_empty());
    }

    #[test]
    fn recursion_counts_inclusive_cost_once() {
        let mut p = Profiler::new(0x1000);
        // main calls r; r calls itself once; each level does one add.
        p.instruction(0x1000, ONE, ControlFlowOp::Bsr, 0x2000, 0xFFC, false, 0);
        p.instruction(0x2000, ONE, ControlFlowOp::Bsr, 0x2000, 0xFF8, false, 0);
        p.instruction(0x2000, ONE, ControlFlowOp::Rts, 0x2002, 0xFFC, false, 0);
        p.instruction(0x2002, ONE, ControlFlowOp::Rts, 0x1002, 0x1000, false, 0);
        let r = p.functions()[&0x2000];
        assert_eq!(r.calls, 2);
        // Outermost call: bsr + rts + rts after its own frame opened = 3
        // (the inner call's instructions are inside it, counted once).
        assert_eq!(r.inclusive.instructions, 3);
        // The inner call alone, on the self-edge.
        assert_eq!(
            p.edges()[&(0x2000, 0x2000, 0x2000)].inclusive.instructions,
            1
        );
    }

    #[test]
    fn a_return_that_skips_frames_closes_them_all() {
        let mut p = Profiler::new(0x1000);
        p.instruction(0x1000, ONE, ControlFlowOp::Bsr, 0x2000, 0xFFC, false, 0);
        p.instruction(0x2000, ONE, ControlFlowOp::Bsr, 0x3000, 0xFF8, false, 0);
        // g unwinds straight to main's caller: the stack rises past both.
        p.instruction(0x3000, ONE, ControlFlowOp::Rts, 0x1002, 0x1000, false, 0);
        // Nothing is left open to be charged for the rest of the run.
        p.instruction(0x1002, ONE, ControlFlowOp::Other, 0x1004, 0x1000, false, 0);
        p.finish();
        assert_eq!(p.functions()[&0x2000].inclusive.instructions, 2);
    }

    // --- samples ---

    fn plain(p: &mut Profiler, pc: u32, cycles: u64) {
        let cost = Cost {
            instructions: 1,
            cycles,
        };
        p.instruction(pc, cost, ControlFlowOp::Other, pc + 2, 0xFFC, false, 0);
    }

    #[test]
    fn a_sample_is_taken_every_period_of_cycles_in_the_instruction_running() {
        let mut p = Profiler::new(0x1000);
        p.enable_sampling(10);
        // 4-cycle instructions at 0x1000, 0x1002, ... : cycles 0-4, 4-8,
        // 8-12 (the sample at 10), 12-16, 16-20 (the sample at 20).
        for i in 0..5 {
            plain(&mut p, 0x1000 + 2 * i, 4);
        }
        let samples = p.samples();
        assert_eq!(samples.len(), 2);
        assert_eq!((samples[0].pc, samples[0].cycle), (0x1004, 10));
        assert_eq!((samples[1].pc, samples[1].cycle), (0x1008, 20));
        assert_eq!(p.sampled(), 2);
    }

    #[test]
    fn a_long_instruction_is_sampled_as_often_as_its_cycles_say() {
        let mut p = Profiler::new(0x1000);
        p.enable_sampling(10);
        plain(&mut p, 0x1000, 35);
        let cycles: Vec<_> = p.samples().iter().map(|s| (s.pc, s.cycle)).collect();
        assert_eq!(cycles, [(0x1000, 10), (0x1000, 20), (0x1000, 30)]);
    }

    #[test]
    fn nothing_is_sampled_without_a_cycle_count_or_without_asking() {
        let mut p = Profiler::new(0x1000);
        p.enable_sampling(10);
        for i in 0..50 {
            plain(&mut p, 0x1000 + 2 * i, 0);
        }
        assert!(p.samples().is_empty());
        let mut q = Profiler::new(0x1000);
        plain(&mut q, 0x1000, 100);
        assert!(q.samples().is_empty());
        assert_eq!(q.sampled(), 0);
    }

    #[test]
    fn a_samples_chain_is_the_open_calls_return_addresses_innermost_first() {
        let mut p = Profiler::new(0x1000);
        p.enable_sampling(10);
        let four = Cost {
            instructions: 1,
            cycles: 4,
        };
        // main calls f (returning to 0x1006), which calls g (returning to
        // 0x2006); then a sample falls inside g, then after both returned.
        p.instruction(
            0x1002,
            four,
            ControlFlowOp::Bsr,
            0x2000,
            0xFFC,
            false,
            0x1006,
        );
        p.instruction(
            0x2002,
            four,
            ControlFlowOp::Bsr,
            0x3000,
            0xFF8,
            false,
            0x2006,
        );
        p.instruction(0x3000, four, ControlFlowOp::Other, 0x3002, 0xFF8, false, 0); // 8..12: sample at 10
        p.instruction(0x3002, four, ControlFlowOp::Rts, 0x2006, 0xFFC, false, 0);
        p.instruction(0x2006, four, ControlFlowOp::Rts, 0x1006, 0x1000, false, 0);
        for i in 0..3 {
            plain(&mut p, 0x1006 + 2 * i, 4); // 20..32: the sample at 30
        }
        let chains = p.chains();
        let at = |i: usize| chains[p.samples()[i].chain as usize].clone();
        assert_eq!(p.samples()[0].pc, 0x3000);
        assert_eq!(at(0), [0x2006, 0x1006], "g, then f, innermost first");
        // The sample at 20 is in f's return, g already closed.
        assert_eq!(p.samples()[1].pc, 0x2006);
        assert_eq!(at(1), [0x1006]);
        assert_eq!(p.samples()[2].pc, 0x100A);
        assert!(at(2).is_empty(), "back in main there are no open calls");
    }

    #[test]
    fn the_same_chain_is_kept_once() {
        let mut p = Profiler::new(0x1000);
        p.enable_sampling(2);
        for i in 0..20 {
            plain(&mut p, 0x1000 + 2 * i, 2);
        }
        assert_eq!(p.samples().len(), 20);
        assert_eq!(p.chains().len(), 1);
    }

    #[test]
    fn finish_closes_calls_still_open() {
        let mut p = Profiler::new(0x1000);
        p.instruction(0x1000, ONE, ControlFlowOp::Bsr, 0x2000, 0xFFC, false, 0);
        p.instruction(0x2000, ONE, ControlFlowOp::Other, 0x2002, 0xFFC, false, 0);
        p.finish();
        assert_eq!(p.functions()[&0x2000].inclusive.instructions, 1);
    }
}
