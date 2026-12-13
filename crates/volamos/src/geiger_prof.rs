//! `--geiger-profile FILE` (issue #456's follow-on): the run's samples in the
//! profile format of [tinic/geiger], a sampling profiler for real Amigas, so
//! that its `geiger-report` -- flame graphs, source and 68k disassembly,
//! `--diff` against a profile taken on a real machine -- reads a volamos run.
//!
//! [tinic/geiger]: https://github.com/tinic/geiger
//!
//! # The format
//!
//! Geiger documents it in `host/geiger-report`'s reader, which this follows
//! (commit `5132e33`): big-endian, version 4 of the `'APR2'` file. A header of
//! 28 longwords and 4 more for version 4, then in this order the segment
//! table (the base and size of each hunk), the library, LVO, mark, range,
//! task and window tables (all empty here but the one task), the samples
//! (PC, SR, exception frame format, task, beam position), the library
//! segments and call tables (empty), and one call stack per sample. The
//! reader checks that the file is exactly as long as its header says, and
//! that fields are in range, so a mistake in a count is refused, not
//! misread.
//!
//! # What a volamos sample is
//!
//! Geiger takes an interrupt at a fixed rate and records where the CPU was.
//! volamos has no interrupt to take, but it counts cycles under
//! `--clock-mhz`, so it takes a sample every `clock / rate` cycles of
//! emulated time: the instruction running at that moment ([`Profiler`]'s
//! sampling). Differences from a real capture, all of which the report
//! copes with:
//!
//! - **The beam position is made up from the cycle count**, as a PAL
//!   machine's would run: the colour clock is 3 546 895 Hz and a frame 312
//!   lines of 227. Samples are a fixed time apart, so nothing is missed.
//! - **Time in library handlers is not sampled**: they run in no emulated
//!   time, so a profile has none of Kickstart in it. Geiger's own shows
//!   `exec.library` for the time a real program spends there.
//! - **The call stack is the exact one** (mode 0, the frame-pointer chain,
//!   but not read from a frame pointer): the return address of each open
//!   call, innermost first, whatever the program was built with.
//! - **The CPU is the one asked for with `--cpu`**: `AttnFlags` says so, the
//!   SR is a user-mode one and the exception frame format is 0 (not checked
//!   on a 68000, which has none), as for a program on a real machine. One
//!   task, the program.
//! - **Samples are periodic**, as Geiger's are, so a loop whose length
//!   divides the period can be sampled at one point of it: a higher
//!   `--geiger-rate` helps.
//!
//! [`Profiler`]: volamos_core::profile::Profiler

use volamos_core::loader::{HunkFile, LoadResult};
use volamos_core::profile::Profiler;

/// `'APR2'`.
const MAGIC: u32 = 0x4150_5232;
const VERSION: u32 = 4;

/// The header's `flags`: the exception frames were checked and are all
/// format 0.
const FMTVALID: u32 = 1;
/// The header's `flags`: the sample buffer filled and the tail is missing.
const OVERFLOW: u32 = 2;

/// A PAL Amiga: the colour clock in Hz, colour clocks to a line, lines to a
/// frame. The reader derives the time of a sample from the beam position,
/// which wraps every frame.
const COLOR_CLOCK_HZ: u64 = 3_546_895;
const CCK_LINE: u64 = 227;
const FRAME_LINES: u64 = 312;
const FRAME_CCK: u64 = CCK_LINE * FRAME_LINES;

/// The deepest call stack the format keeps per sample.
pub const MAX_STACK_DEPTH: usize = 64;

/// The default rate, Geiger's own.
pub const DEFAULT_RATE: u32 = 1000;

/// The task every sample belongs to. Nothing reads a task's address but to
/// tell one from another, and there is one.
const TASK: u32 = 0x0000_0400;

/// What a capture is a capture of.
pub struct Capture<'a> {
    pub file: &'a HunkFile,
    pub load: &'a LoadResult,
    /// The program's name, as the task is called.
    pub program: &'a str,
    /// Samples a second of emulated time.
    pub rate: u32,
    /// The CPU's clock, which `--clock-mhz` gave.
    pub clock_hz: u64,
    /// `ExecBase.AttnFlags` of the CPU that ran it.
    pub attn_flags: u16,
    /// Whether the CPU stacks a format word (every one but the 68000).
    pub has_format_word: bool,
}

/// Emulated cycles to colour clocks, then to the beam position a sample
/// would have read: `VPOSR`'s bit 0 and `VHPOSR`'s line byte and colour
/// clock, the way the reader takes them apart.
fn beam(cycle: u64, clock_hz: u64) -> (u32, u64) {
    let cck = (u128::from(cycle) * u128::from(COLOR_CLOCK_HZ) / u128::from(clock_hz)) as u64;
    let in_frame = cck % FRAME_CCK;
    let (line, hpos) = (in_frame / CCK_LINE, in_frame % CCK_LINE);
    let raw = (((line >> 8) & 1) << 16) | ((line & 0xFF) << 8) | hpos;
    (raw as u32, cck)
}

/// The profile file for `capture`, from what `profiler` sampled.
pub fn encode(profiler: &Profiler, capture: &Capture) -> Vec<u8> {
    let samples = profiler.samples();
    let depth = profiler
        .chains()
        .iter()
        .map(Vec::len)
        .max()
        .unwrap_or(0)
        .min(MAX_STACK_DEPTH);
    let taken = profiler.sampled();
    let stored = samples.len() as u64;

    let mut times = Vec::with_capacity(samples.len());
    for sample in samples {
        times.push(beam(sample.cycle, capture.clock_hz));
    }
    let span = match (times.first(), times.last()) {
        (Some(first), Some(last)) => last.1 - first.1,
        _ => 0,
    };

    // One entry per hunk that was loaded somewhere.
    let segments: Vec<(u32, u32)> = capture
        .file
        .hunks
        .iter()
        .zip(&capture.load.hunk_addrs)
        .map(|(hunk, base)| (*base, (hunk.reserved_size as u32).div_ceil(4) * 4))
        .collect();

    let mut out = Vec::new();
    let long = |out: &mut Vec<u8>, v: u32| out.extend_from_slice(&v.to_be_bytes());
    let mut flags = 0;
    if capture.has_format_word {
        flags |= FMTVALID;
    }
    if taken > stored {
        flags |= OVERFLOW;
    }
    let header = [
        MAGIC,
        VERSION,
        flags,
        capture.rate,
        taken as u32,
        stored as u32,
        (taken - stored) as u32,
        0, // VBR
        u32::from(capture.attn_flags),
        4, // the interrupt level Geiger samples on
        segments.len() as u32,
        0,  // libraries
        0,  // LVOs
        0,  // marks
        40, // Exec version: Kickstart 3.1
        0,  // ranges
        1,  // tasks
        0,  // windows
        FRAME_CCK as u32,
        COLOR_CLOCK_HZ as u32,
        (span / FRAME_CCK) as u32, // the frames the run went through
        3,                         // the audio channel Geiger would have sampled with
        0,                         // the frames Geiger's window table covers
        0,                         // library segments
        0,                         // call windows
        0,
        0,
        0, // the watched range
        // version 4
        depth as u32,
        0, // stacks are frame-pointer chains
        0, // Emu68's JIT grain
        0, // not Emu68
    ];
    for word in header {
        long(&mut out, word);
    }

    for &(base, size) in &segments {
        long(&mut out, base);
        long(&mut out, size);
    }

    // The one task, named for the program: 28 bytes, as Geiger keeps it.
    long(&mut out, TASK);
    let mut name = [0u8; 28];
    let program = capture.program.rsplit(['/', ':']).next().unwrap_or("");
    for (to, from) in name.iter_mut().take(27).zip(program.bytes()) {
        *to = from;
    }
    out.extend_from_slice(&name);

    for (sample, (raw, _)) in samples.iter().zip(&times) {
        long(&mut out, sample.pc);
        out.extend_from_slice(&0u16.to_be_bytes()); // SR: user mode, no mask
        out.extend_from_slice(&0u16.to_be_bytes()); // frame format 0
        long(&mut out, TASK);
        long(&mut out, *raw);
    }

    for sample in samples {
        let chain = &profiler.chains()[sample.chain as usize];
        for i in 0..depth {
            long(&mut out, chain.get(i).copied().unwrap_or(0));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_beam_wraps_each_frame_and_splits_into_line_and_colour_clock() {
        // One colour clock in is hpos 1 on line 0; a line in, line 1.
        let hz = COLOR_CLOCK_HZ; // one cycle a colour clock
        assert_eq!(beam(1, hz), (1, 1));
        assert_eq!(beam(CCK_LINE, hz).0, 1 << 8);
        // Line 256 sets VPOSR's bit, line 255 does not.
        assert_eq!(beam(255 * CCK_LINE, hz).0, 0xFF << 8);
        assert_eq!(beam(256 * CCK_LINE, hz).0, 1 << 16);
        // And the frame wraps to the start, with the colour clocks running on.
        assert_eq!(beam(FRAME_CCK, hz), (0, FRAME_CCK));
        assert_eq!(beam(FRAME_CCK + 5, hz).0, 5);
    }

    #[test]
    fn a_cpu_clock_is_scaled_to_the_colour_clock() {
        // A 7.09 MHz 68000 runs about two cycles per colour clock.
        let (_, cck) = beam(7_093_790, 7_093_790);
        assert_eq!(cck, COLOR_CLOCK_HZ);
        let (_, cck) = beam(7_093_790, 14_187_580);
        assert_eq!(cck, COLOR_CLOCK_HZ / 2);
    }
}
