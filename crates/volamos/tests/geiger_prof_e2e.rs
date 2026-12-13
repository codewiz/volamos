//! End-to-end tests for `--geiger-profile FILE`: the run's samples in the
//! profile format of tinic/geiger (see `src/geiger_prof.rs`), run on the
//! Geiger test programs in `fixtures/geiger/`.
//!
//! The file is parsed here the way Geiger's `geiger-report` parses it: a
//! header of counts, then sections whose sizes the header gives, and the
//! whole file exactly as long as they add up to. `geiger-report` itself is
//! not a dependency of these tests; it read every file these tests make,
//! and ended `stacks: PASS` on `geigerchain` and `0 failures, PASS` on
//! `geigerspin`'s containment check, when the feature was written.
//!
//! Each run happens in its own temp directory, used as `$HOME` and the
//! working directory, so no developer's `.volamos` leaks in.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures");

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("volamos-geigerprof-{tag}-{pid}-{n}"));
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

struct Run {
    output: Output,
    prof: Vec<u8>,
    callgrind: String,
    /// What `geigerspin`'s `RANGES=TMP:spin.ranges` wrote, if it ran.
    ranges: String,
}

impl Run {
    fn stderr(&self) -> String {
        String::from_utf8_lossy(&self.output.stderr).into_owned()
    }
}

/// `volamos --profile prof.cg --geiger-profile out.prof <flags> <fixture>
/// <args>` in a fresh directory.
fn run(flags: &[&str], fixture: &str, args: &[&str]) -> Run {
    let dir = TempDir::new("run");
    let output = Command::new(env!("CARGO_BIN_EXE_volamos"))
        .env("HOME", dir.path())
        .current_dir(dir.path())
        .args(["--profile", "prof.cg", "--geiger-profile", "out.prof"])
        .arg("-V")
        .arg(format!("TMP:{}", dir.path().display()))
        .args(flags)
        .arg(format!("{FIXTURES}/{fixture}"))
        .args(args)
        .output()
        .expect("failed to run volamos");
    Run {
        prof: fs::read(dir.path().join("out.prof")).unwrap_or_default(),
        callgrind: fs::read_to_string(dir.path().join("prof.cg")).unwrap_or_default(),
        ranges: fs::read_to_string(dir.path().join("spin.ranges")).unwrap_or_default(),
        output,
    }
}

fn be32(blob: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(blob[at..at + 4].try_into().unwrap())
}

/// A profile as `geiger-report` reads one.
struct Prof {
    version: u32,
    flags: u32,
    rate: u32,
    hits: u32,
    stored: u32,
    dropped: u32,
    attnflags: u32,
    framecck: u32,
    colorclock: u32,
    frames: u32,
    segs: Vec<(u32, u32)>,
    tasks: Vec<(u32, String)>,
    /// `(pc, sr, format, task, beam)` per sample.
    samples: Vec<(u32, u16, u16, u32, u32)>,
    depth: usize,
    stacks: Vec<Vec<u32>>,
}

fn parse(blob: &[u8]) -> Prof {
    assert!(blob.len() >= 32 * 4, "too short for a header");
    let h = |i: usize| be32(blob, 4 * i);
    assert_eq!(h(0), 0x4150_5232, "'APR2'");
    let (nsegs, nlibs, nlvos, nmarks) = (h(10), h(11), h(12), h(13));
    let (nranges, ntasks, nwindows) = (h(15), h(16), h(17));
    let (stored, nlibsegs, ncalls, callwords) = (h(5), h(23), h(24), h(25));
    let depth = h(28) as usize;
    assert_eq!(h(29), 0, "stacks are frame-pointer chains");
    assert_eq!((nlibs, nlvos, nmarks, nranges, nwindows), (0, 0, 0, 0, 0));
    assert_eq!((nlibsegs, ncalls, callwords), (0, 0, 0));

    // Every section is a count in the header times a record size, so the
    // file has exactly one right length.
    let want = 32 * 4
        + nsegs as usize * 8
        + ntasks as usize * 32
        + stored as usize * 16
        + stored as usize * 4 * depth;
    assert_eq!(blob.len(), want, "the file is as long as its header says");

    let mut at = 32 * 4;
    let segs = (0..nsegs)
        .map(|i| {
            (
                be32(blob, at + 8 * i as usize),
                be32(blob, at + 8 * i as usize + 4),
            )
        })
        .collect();
    at += nsegs as usize * 8;
    let tasks = (0..ntasks as usize)
        .map(|i| {
            let name = &blob[at + 32 * i + 4..at + 32 * i + 32];
            let end = name.iter().position(|&b| b == 0).unwrap_or(28);
            (
                be32(blob, at + 32 * i),
                String::from_utf8_lossy(&name[..end]).into_owned(),
            )
        })
        .collect();
    at += ntasks as usize * 32;
    let samples = (0..stored as usize)
        .map(|i| {
            let o = at + 16 * i;
            (
                be32(blob, o),
                u16::from_be_bytes([blob[o + 4], blob[o + 5]]),
                u16::from_be_bytes([blob[o + 6], blob[o + 7]]),
                be32(blob, o + 8),
                be32(blob, o + 12),
            )
        })
        .collect();
    at += stored as usize * 16;
    let stacks = (0..stored as usize)
        .map(|i| {
            (0..depth)
                .map(|d| be32(blob, at + 4 * (i * depth + d)))
                .collect()
        })
        .collect();
    Prof {
        version: h(1),
        flags: h(2),
        rate: h(3),
        hits: h(4),
        stored,
        dropped: h(6),
        attnflags: h(8),
        framecck: h(18),
        colorclock: h(19),
        frames: h(20),
        segs,
        tasks,
        samples,
        depth,
        stacks,
    }
}

/// The `Cycles` total of a callgrind file's summary.
fn total_cycles(callgrind: &str) -> u64 {
    callgrind
        .lines()
        .find_map(|l| l.strip_prefix("summary: "))
        .and_then(|s| s.split(' ').nth(1))
        .and_then(|n| n.parse().ok())
        .expect("a summary with cycles")
}

#[test]
fn the_file_is_a_version_4_geiger_profile_with_the_runs_samples() {
    let run = run(
        &[
            "--cpu",
            "68040",
            "--clock-mhz",
            "25",
            "--geiger-rate",
            "10000",
        ],
        "geiger/geigerchain",
        &["N=2000"],
    );
    assert_eq!(run.output.status.code(), Some(0), "{}", run.stderr());
    let prof = parse(&run.prof);
    assert_eq!(prof.version, 4);
    assert_eq!(prof.rate, 10_000);
    assert_eq!((prof.colorclock, prof.framecck), (3_546_895, 312 * 227));

    // A sample every 2500 cycles of the run's cycles, exactly.
    let cycles = total_cycles(&run.callgrind);
    let expected = cycles / (25_000_000 / 10_000);
    assert_eq!(u64::from(prof.stored), expected, "one sample per period");
    assert_eq!((prof.hits, prof.dropped), (prof.stored, 0));
    assert!(prof.stored > 100, "a run long enough to mean something");

    // The 68040: its AttnFlags, and exception frames with a format word.
    assert_eq!(prof.attnflags & 0xF, 0xF, "68010 to 68040");
    assert_eq!(prof.flags & 1, 1, "frame formats checked");

    // The segment table is where the hunks were loaded, and every sample is
    // in one of them; one task, named for the program, owns them all.
    assert_eq!(prof.segs.len(), 3, "code, data and bss");
    let in_hunk = |pc: u32| prof.segs.iter().any(|&(b, n)| pc >= b && pc < b + n);
    assert_eq!(prof.tasks.len(), 1);
    assert_eq!(prof.tasks[0].1, "geigerchain");
    for &(pc, sr, format, task, _) in &prof.samples {
        assert!(in_hunk(pc), "sample at {pc:#x} is in no hunk");
        assert_eq!((sr, format, task), (0, 0, prof.tasks[0].0));
    }
}

#[test]
fn the_beam_position_runs_on_with_emulated_time_and_wraps_each_frame() {
    let run = run(
        &[
            "--cpu",
            "68000",
            "--clock-mhz",
            "7.09",
            "--geiger-rate",
            "5000",
        ],
        "geiger/geigerchain",
        &["N=2000"],
    );
    let prof = parse(&run.prof);
    // Unwrap it as the reader does: a position that goes back is a frame.
    let line = 227u64;
    let frame = u64::from(prof.framecck);
    let (mut base, mut prev, mut times) = (0u64, None::<u64>, Vec::new());
    for &(.., raw) in &prof.samples {
        let vpos = u64::from(((raw >> 16) & 1) << 8 | ((raw >> 8) & 0xFF));
        let hpos = u64::from(raw & 0xFF);
        assert!(hpos < line, "hpos {hpos} is a colour clock in a line");
        let pos = vpos * line + hpos;
        if prev.is_some_and(|p| pos < p) {
            base += frame;
        }
        prev = Some(pos);
        times.push(base + pos);
    }
    // Samples are a fixed time apart: 1/5000 s of colour clocks, to a clock.
    let nominal = f64::from(prof.colorclock) / f64::from(prof.rate);
    for pair in times.windows(2) {
        let step = (pair[1] - pair[0]) as f64;
        assert!(
            (step - nominal).abs() <= 1.0,
            "a step of {step}, not {nominal}"
        );
    }
    // And the header's frames are the ones the samples went through.
    let seen = (times.last().unwrap() - times[0]) / frame;
    assert!(
        seen.abs_diff(u64::from(prof.frames)) <= 1,
        "{seen} frames seen, {} in the header",
        prof.frames
    );
}

#[test]
fn call_stacks_are_the_return_addresses_of_the_chains_innermost_first() {
    let run = run(
        &[
            "--cpu",
            "68000",
            "--clock-mhz",
            "7.09",
            "--geiger-rate",
            "14000",
        ],
        "geiger/geigerchain-nofp",
        &["N=2000"],
    );
    let prof = parse(&run.prof);
    // Chains are one deeper than the program's own: `main` was called, by
    // the start-up code, and that call is open for the whole run.
    assert!(prof.depth >= 4, "the chain through chain_mid is four deep");
    let in_code = |a: u32| {
        let (base, size) = prof.segs[0];
        a >= base && a < base + size
    };
    // Each stack runs out into zeros, never starts with one, and every
    // address in it is code and a return address (even, and one a call
    // precedes).
    let depths: Vec<usize> = prof
        .stacks
        .iter()
        .map(|stack| {
            let n = stack.iter().take_while(|&&a| a != 0).count();
            assert!(stack[n..].iter().all(|&a| a == 0), "a hole in {stack:x?}");
            assert!(stack[..n].iter().all(|&a| in_code(a) && a % 2 == 0));
            n
        })
        .collect();
    // geigerchain's two chains into the leaf do the same work in it, so its
    // samples split between a stack of four (the start-up code's call of
    // main, main's of outer_a, outer_a's of mid, mid's of the leaf) and one
    // of three (main's call of outer_b instead), and the split is even.
    let (four, three) = (
        depths.iter().filter(|&&d| d == 4).count(),
        depths.iter().filter(|&&d| d == 3).count(),
    );
    assert!(four > 1000 && three > 1000, "{four} and {three}");
    let diff = four.abs_diff(three) as f64 / (four + three) as f64;
    assert!(diff < 0.01, "the chains split {four}/{three}");
    // The outermost return address is the start-up code's, the same in every
    // stack of either chain (the few samples in the start-up and exit code
    // have stacks of their own).
    let outermost: Vec<u32> = prof
        .stacks
        .iter()
        .map(|s| s.iter().take_while(|&&a| a != 0).collect::<Vec<_>>())
        .filter(|s| s.len() == 3 || s.len() == 4)
        .map(|s| *s[s.len() - 1])
        .collect();
    let mut counts = std::collections::BTreeMap::<u32, usize>::new();
    for a in &outermost {
        *counts.entry(*a).or_default() += 1;
    }
    let most = counts.values().max().copied().unwrap_or(0);
    assert!(
        most * 100 >= outermost.len() * 99,
        "main's return address is one address: {counts:x?}"
    );
}

#[test]
fn a_kernels_share_of_the_samples_is_its_share_of_the_cycles() {
    let run = run(
        &[
            "--cpu",
            "68000",
            "--clock-mhz",
            "7.09",
            "--geiger-rate",
            "2000",
        ],
        "geiger/geigerspin",
        &["SCALE=1", "RANGES=TMP:spin.ranges"],
    );
    assert_eq!(run.output.status.code(), Some(0), "{}", run.stderr());
    let prof = parse(&run.prof);
    // spin_a, spin_b and spin_c cost 18, 26 and 42 cycles a turn for
    // 2 700 000, 900 000 and 220 000 turns (`tests/geiger_oracles_e2e.rs`),
    // in a run of about 92.7 million cycles: 52.4%, 25.2% and 10.0%.
    let cycles = total_cycles(&run.callgrind) as f64;
    let total = f64::from(prof.stored);
    // Where each kernel is: the program wrote it down, for Geiger's checker
    // (`range spin_a 0x0000452c 0x0000453c`).
    let range = |name: &str| -> (u32, u32) {
        let line = run
            .ranges
            .lines()
            .find(|l| l.starts_with(&format!("range {name} ")))
            .unwrap_or_else(|| panic!("no range for {name} in {:?}", run.ranges));
        let mut words = line
            .split(' ')
            .skip(2)
            .map(|w| u32::from_str_radix(w.trim_start_matches("0x"), 16).expect("a hex address"));
        (words.next().unwrap(), words.next().unwrap())
    };
    let own_cycles = |name: &str| -> f64 {
        let block = run
            .callgrind
            .split("\n\n")
            .find(|b| b.lines().any(|l| l == format!("fn=_{name}")))
            .unwrap_or_else(|| panic!("no _{name}"));
        let own: u64 = block
            .lines()
            .find(|l| l.starts_with("0 "))
            .and_then(|l| l.split(' ').nth(2))
            .and_then(|n| n.parse().ok())
            .unwrap();
        own as f64
    };
    let mut in_kernels = 0.0;
    for name in ["spin_a", "spin_b", "spin_c"] {
        let (lo, hi) = range(name);
        let sampled = prof
            .samples
            .iter()
            .filter(|s| s.0 >= lo && s.0 < hi)
            .count() as f64;
        in_kernels += sampled;
        let exact = own_cycles(name) / cycles;
        assert!(
            (sampled / total - exact).abs() < 0.005,
            "{name}: {:.2}% of the samples, {:.2}% of the cycles",
            sampled / total * 100.0,
            exact * 100.0
        );
    }
    // Together the kernels are nine tenths of the run.
    assert!(
        in_kernels / total > 0.85,
        "{:.1}%",
        in_kernels / total * 100.0
    );
}

#[test]
fn without_a_clock_there_is_nothing_to_sample_and_it_says_so() {
    let run = run(&[], "hello", &[]);
    assert_eq!(run.output.status.code(), Some(98), "{}", run.stderr());
    assert!(
        run.stderr().contains("--geiger-profile needs --clock-mhz"),
        "{}",
        run.stderr()
    );
    assert!(run.prof.is_empty(), "nothing written");
}

#[test]
fn a_run_shorter_than_a_sample_is_written_empty_and_says_so() {
    let run = run(&["--cpu", "68000", "--clock-mhz", "7"], "hello", &[]);
    assert_eq!(run.output.status.code(), Some(0), "{}", run.stderr());
    assert!(
        run.stderr().contains("0 samples at 1000 Hz"),
        "{}",
        run.stderr()
    );
    assert!(
        run.stderr().contains("raise --geiger-rate"),
        "{}",
        run.stderr()
    );
    let prof = parse(&run.prof);
    assert_eq!((prof.stored, prof.depth), (0, 0));
}

#[test]
fn the_rate_is_a_whole_number_in_the_range_the_reader_takes() {
    for bad in ["0", "20001", "fast"] {
        let run = run(&["--clock-mhz", "7", "--geiger-rate", bad], "hello", &[]);
        assert_eq!(run.output.status.code(), Some(2), "rate {bad}");
    }
    // And a rate means nothing without a file to write.
    let dir = TempDir::new("rate");
    let out = Command::new(env!("CARGO_BIN_EXE_volamos"))
        .env("HOME", dir.path())
        .current_dir(dir.path())
        .args(["--clock-mhz", "7", "--geiger-rate", "500"])
        .arg(format!("{FIXTURES}/hello"))
        .output()
        .expect("failed to run volamos");
    assert_eq!(out.status.code(), Some(2));
}
