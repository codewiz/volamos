//! `--profile` checked against the test programs of tinic/geiger, a sampling
//! profiler for real Amigas (MIT; see `fixtures/geiger/`). They were written
//! to prove a profiler on a program that is not part of it, which is the
//! same question here: does volamos's profile say what the program really
//! did? Unlike Geiger's sampled one it is exact, so the answers are
//! equalities, not shares within a tolerance.
//!
//! - **`geigerchain`** has two call chains into one leaf, doing the same work
//!   in it, `main -> chain_outer_a -> chain_mid -> chain_leaf` and
//!   `main -> chain_outer_b -> chain_leaf`. The call graph has to be exactly
//!   that, and the leaf's cost split exactly in half between the two. The
//!   `-nofp` build is the same without frame pointers, which Geiger's own
//!   walker has to cope with and a call graph taken from the calls does not.
//! - **`geigerspin`** is three assembly kernels with no calls in them, whose
//!   loops are two, three and five instructions. Their instruction counts
//!   are arithmetic, and on a 68000 so are their cycles, from the MC68000
//!   User's Manual's timings (see [`kernel_cycles`]).
//!
//! Each run happens in its own temp directory, used as `$HOME` and the
//! working directory, so no developer's `.volamos` leaks in.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/geiger");

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("volamos-geiger-{tag}-{pid}-{n}"));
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
    callgrind: String,
}

impl Run {
    fn stderr(&self) -> String {
        String::from_utf8_lossy(&self.output.stderr).into_owned()
    }
}

/// Runs `fixtures/geiger/<program>` with `--profile` and `flags`, and the
/// program's own `args`.
fn run(flags: &[&str], program: &str, args: &[&str]) -> Run {
    let dir = TempDir::new("run");
    let output = Command::new(env!("CARGO_BIN_EXE_volamos"))
        .env("HOME", dir.path())
        .current_dir(dir.path())
        .args(["--profile", "prof.cg"])
        .args(flags)
        .arg(format!("{FIXTURES}/{program}"))
        .args(args)
        .output()
        .expect("failed to run volamos");
    let callgrind = fs::read_to_string(dir.path().join("prof.cg")).unwrap_or_default();
    let run = Run { output, callgrind };
    assert_eq!(
        run.output.status.code(),
        Some(0),
        "{program} failed: {}",
        run.stderr()
    );
    assert!(!run.callgrind.is_empty(), "no profile: {}", run.stderr());
    run
}

/// The lines of the callgrind block `fn=<name>`, up to the blank line.
fn block<'a>(callgrind: &'a str, name: &str) -> Vec<&'a str> {
    callgrind
        .split("\n\n")
        .filter(|b| b.lines().any(|l| l == format!("fn={name}")))
        .flat_map(|b| b.lines())
        .collect()
}

/// The numbers on a cost line (`<line> <cost>...`), after the position.
fn costs(line: &str) -> Vec<u64> {
    line.split(' ')
        .skip(1)
        .map(|n| {
            n.parse()
                .unwrap_or_else(|_| panic!("not a cost line: {line:?}"))
        })
        .collect()
}

/// A function's own cost: its cost lines that are not the cost of a call.
/// In a callgrind block a `calls=` line is followed by the line that gives
/// the callee's inclusive cost for those calls.
fn self_cost(callgrind: &str, name: &str) -> Vec<u64> {
    let lines = block(callgrind, name);
    assert!(!lines.is_empty(), "no function {name} in\n{callgrind}");
    let mut total: Vec<u64> = Vec::new();
    let mut after_calls = false;
    for line in lines {
        if line.starts_with("calls=") {
            after_calls = true;
            continue;
        }
        let is_cost = line.starts_with(|c: char| c.is_ascii_digit());
        if is_cost && !after_calls {
            let c = costs(line);
            total.resize(c.len(), 0);
            for (t, c) in total.iter_mut().zip(c) {
                *t += c;
            }
        }
        after_calls = false;
    }
    total
}

/// What `caller` spent in the calls it made to `callee`: how many, and the
/// inclusive cost of them.
fn call_edge(callgrind: &str, caller: &str, callee: &str) -> (u64, Vec<u64>) {
    let lines = block(callgrind, caller);
    let at = lines
        .iter()
        .position(|l| *l == format!("cfn={callee}"))
        .unwrap_or_else(|| panic!("{caller} does not call {callee}: {lines:?}"));
    let calls: u64 = lines[at + 1]
        .strip_prefix("calls=")
        .and_then(|rest| rest.split(' ').next())
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("no calls= after cfn={callee}: {lines:?}"));
    (calls, costs(lines[at + 2]))
}

/// Every callee `caller` calls, so a call that should not be there shows.
fn callees(callgrind: &str, caller: &str) -> Vec<String> {
    block(callgrind, caller)
        .iter()
        .filter_map(|l| l.strip_prefix("cfn="))
        .map(str::to_string)
        .collect()
}

fn check_chains(program: &str) {
    const N: u64 = 1000;
    const ROUNDS: u64 = 20;
    let run = run(&[], program, &["N=1000"]);
    let cg = &run.callgrind;

    // The graph is exactly the two chains, 20 rounds of each.
    for (caller, callee) in [
        ("_main", "_chain_outer_a"),
        ("_main", "_chain_outer_b"),
        ("_chain_outer_a", "_chain_mid"),
        ("_chain_mid", "_chain_leaf"),
        ("_chain_outer_b", "_chain_leaf"),
    ] {
        let (calls, _) = call_edge(cg, caller, callee);
        assert_eq!(calls, ROUNDS, "{caller} -> {callee} in {program}");
    }
    let chain_callees = |f: &str| -> Vec<String> {
        callees(cg, f)
            .into_iter()
            .filter(|c| c.starts_with("_chain_"))
            .collect()
    };
    assert_eq!(chain_callees("_chain_outer_a"), ["_chain_mid"]);
    assert_eq!(chain_callees("_chain_outer_b"), ["_chain_leaf"]);
    assert_eq!(chain_callees("_chain_mid"), ["_chain_leaf"]);
    assert!(
        chain_callees("_chain_leaf").is_empty(),
        "the leaf calls nothing"
    );

    // Both chains do the same work in the leaf, so the leaf's cost splits
    // exactly in half between them, and its own cost is the sum of the two.
    let (_, via_mid) = call_edge(cg, "_chain_mid", "_chain_leaf");
    let (_, via_b) = call_edge(cg, "_chain_outer_b", "_chain_leaf");
    assert_eq!(via_mid, via_b, "the two chains' leaf costs in {program}");
    let leaf = self_cost(cg, "_chain_leaf");
    assert_eq!(
        leaf[0],
        via_mid[0] * 2,
        "the leaf's own cost is both chains'"
    );

    // And the leaf is the work: n turns of a loop, 40 times over.
    let total: u64 = cg
        .lines()
        .find_map(|l| l.strip_prefix("summary: "))
        .and_then(|s| s.split(' ').next())
        .and_then(|n| n.parse().ok())
        .expect("a summary line");
    assert!(
        leaf[0] > 2 * ROUNDS * N && leaf[0] * 100 > total * 95,
        "the leaf is {} of {total} instructions in {program}",
        leaf[0]
    );
    // Inclusive costs add up the chain: what a function costs in all, over
    // every call, is its own cost plus what the calls it made cost.
    let (_, outer_a_in) = call_edge(cg, "_main", "_chain_outer_a");
    let (_, mid_in) = call_edge(cg, "_chain_outer_a", "_chain_mid");
    let (_, outer_b_in) = call_edge(cg, "_main", "_chain_outer_b");
    assert_eq!(mid_in[0], self_cost(cg, "_chain_mid")[0] + via_mid[0]);
    assert_eq!(
        outer_a_in[0],
        self_cost(cg, "_chain_outer_a")[0] + mid_in[0],
        "outer_a includes mid and the leaf in {program}"
    );
    assert_eq!(
        outer_b_in[0],
        self_cost(cg, "_chain_outer_b")[0] + via_b[0],
        "outer_b includes the leaf in {program}"
    );
}

#[test]
fn geigerchain_has_exactly_its_two_call_chains() {
    check_chains("geigerchain");
}

#[test]
fn geigerchain_without_frame_pointers_has_the_same_call_graph() {
    // Geiger's own stack walker needs a frame pointer or a stack scan; a
    // call graph taken from the calls themselves needs neither.
    check_chains("geigerchain-nofp");
}

/// The cycles of `spin_*(reps)` on a 68000, from the MC68000 User's Manual
/// (section 8, instruction execution times, with no wait states):
///
/// | instruction | cycles |
/// | --- | ---: |
/// | `move.l 4(sp),d0` | 16 |
/// | `beq` not taken | 12 |
/// | `moveq` | 4 |
/// | `subq.l #1,dn` | 8 |
/// | `add.l dn,dn`, `eor.l dn,dn` | 8 |
/// | `bne` taken / not taken | 10 / 12 |
/// | `rts` | 16 |
///
/// A loop turn costs the body plus 10 for the taken branch, and the last
/// turn 2 more, its branch not being taken.
///
/// The 12 for a branch not taken is the word form, 8 for the short one: the
/// source says plain `beq`/`bne`, and the committed binary has the assembler's
/// choice (the word form, which `build.sh`'s binutils gave). If a rebuild
/// chose differently, every cycle figure here moves by 4 for the `beq` and 2
/// for the last `bne`, which is the assembler's doing, not the cycle model's.
fn kernel_cycles(entry: u64, body: u64, reps: u64) -> u64 {
    // `entry` is the `move.l` and `beq` (not taken), 16 + 12, and a `moveq`
    // if there is one; then the loop, and the `rts`.
    entry + (body + 10) * reps + 2 + 16
}

#[test]
fn geigerspin_kernels_cost_exactly_what_their_loops_say() {
    // `SCALE=1` keeps the phases at 2 700 000, 900 000 and 220 000 turns,
    // and 120 000 turns of Forbid()/Permit() in the fourth.
    let run = run(
        &["--cpu", "68000", "--clock-mhz", "7.09"],
        "geigerspin",
        &["SCALE=1"],
    );
    let cg = &run.callgrind;

    // spin_a: subq, bne; spin_b: add, subq, bne; spin_c: add, eor, add,
    // subq, bne. Each has `move`, `beq` and `rts` around the loop, and
    // spin_b and spin_c a `moveq` too.
    let a = self_cost(cg, "_spin_a");
    let b = self_cost(cg, "_spin_b");
    let c = self_cost(cg, "_spin_c");
    assert_eq!(a[0], 2 * 2_700_000 + 3, "spin_a's instructions");
    assert_eq!(b[0], 3 * 900_000 + 4, "spin_b's instructions");
    assert_eq!(c[0], 5 * 220_000 + 4, "spin_c's instructions");

    // The cycles, to the clock: the model is the 68000's own timing.
    assert_eq!(
        a[1],
        kernel_cycles(16 + 12, 8, 2_700_000),
        "spin_a's cycles"
    );
    assert_eq!(
        b[1],
        kernel_cycles(16 + 12 + 4, 8 + 8, 900_000),
        "spin_b's cycles"
    );
    assert_eq!(
        c[1],
        kernel_cycles(16 + 12 + 4, 8 + 8 + 8 + 8, 220_000),
        "spin_c's cycles"
    );

    // The Forbid()/Permit() phase is exec.library work, which runs in no
    // emulated time and is counted instead (see the exit report).
    let stderr = run.stderr();
    assert!(stderr.contains("exec.library/Forbid x120000"), "{stderr}");
    assert!(stderr.contains("exec.library/Permit x120000"), "{stderr}");
}

#[test]
fn the_kernels_are_the_program_not_a_share_of_it() {
    // No calls in a kernel, so nothing it spends is anyone else's: its
    // inclusive cost is its own, and it appears under exactly one caller.
    let run = run(&["--cpu", "68000"], "geigerspin", &["SCALE=1"]);
    let cg = &run.callgrind;
    for kernel in ["_spin_a", "_spin_b", "_spin_c"] {
        assert!(callees(cg, kernel).is_empty(), "{kernel} calls something");
        let (calls, inclusive) = call_edge(cg, "_main", kernel);
        assert_eq!(calls, 1, "{kernel} is called once");
        assert_eq!(
            inclusive[0],
            self_cost(cg, kernel)[0],
            "{kernel}: inclusive is self"
        );
    }
}
