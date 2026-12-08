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
}

impl Profiler {
    /// A profiler for a program that starts at `root`.
    pub fn new(root: u32) -> Self {
        Self {
            root,
            ..Self::default()
        }
    }

    /// Records one executed instruction at `pc`.
    ///
    /// `op` is what the instruction was, from [`crate::m68kops::classify`] on
    /// its opcode before it ran; `new_pc` and `sp` the program counter and
    /// stack pointer after it; `cost` its instructions (1) and cycles.
    /// `native` says a call went into the library jump table.
    pub fn instruction(
        &mut self,
        pc: u32,
        cost: Cost,
        op: ControlFlowOp,
        new_pc: u32,
        sp: u32,
        native: bool,
    ) {
        self.total.add(cost);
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
            p.instruction(0x1000, ONE, ControlFlowOp::Bsr, 0x2000, 0xFFC, false);
            p.instruction(0x2000, ONE, ControlFlowOp::Bsr, 0x3000, 0xFF8, false);
            p.instruction(0x3000, ONE, ControlFlowOp::Other, 0x3002, 0xFF8, false);
            p.instruction(0x3002, ONE, ControlFlowOp::Rts, 0x2002, 0xFFC, false);
            p.instruction(0x2002, ONE, ControlFlowOp::Rts, 0x1002, 0x1000, false);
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
        p.instruction(0x1000, ONE, ControlFlowOp::Jsr, 0x0A00, 0xFFC, true);
        p.instruction(0x1004, ONE, ControlFlowOp::Rts, 0x9000, 0x1000, false);
        assert_eq!(p.native_calls()[&0x0A00], 1);
        assert!(p.functions().is_empty());
    }

    #[test]
    fn recursion_counts_inclusive_cost_once() {
        let mut p = Profiler::new(0x1000);
        // main calls r; r calls itself once; each level does one add.
        p.instruction(0x1000, ONE, ControlFlowOp::Bsr, 0x2000, 0xFFC, false);
        p.instruction(0x2000, ONE, ControlFlowOp::Bsr, 0x2000, 0xFF8, false);
        p.instruction(0x2000, ONE, ControlFlowOp::Rts, 0x2002, 0xFFC, false);
        p.instruction(0x2002, ONE, ControlFlowOp::Rts, 0x1002, 0x1000, false);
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
        p.instruction(0x1000, ONE, ControlFlowOp::Bsr, 0x2000, 0xFFC, false);
        p.instruction(0x2000, ONE, ControlFlowOp::Bsr, 0x3000, 0xFF8, false);
        // g unwinds straight to main's caller: the stack rises past both.
        p.instruction(0x3000, ONE, ControlFlowOp::Rts, 0x1002, 0x1000, false);
        // Nothing is left open to be charged for the rest of the run.
        p.instruction(0x1002, ONE, ControlFlowOp::Other, 0x1004, 0x1000, false);
        p.finish();
        assert_eq!(p.functions()[&0x2000].inclusive.instructions, 2);
    }

    #[test]
    fn finish_closes_calls_still_open() {
        let mut p = Profiler::new(0x1000);
        p.instruction(0x1000, ONE, ControlFlowOp::Bsr, 0x2000, 0xFFC, false);
        p.instruction(0x2000, ONE, ControlFlowOp::Other, 0x2002, 0xFFC, false);
        p.finish();
        assert_eq!(p.functions()[&0x2000].inclusive.instructions, 1);
    }
}
