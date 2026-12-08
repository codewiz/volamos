//! End-to-end tests for `--profile FILE` and `--coverage FILE` (issue #456),
//! run on `fixtures/proftest`, a program whose every count is known:
//! 27 instructions, of which `start` runs 12, `func_a` 9 (3 calls of 3) and
//! `func_b` 6 (3 calls of 2); `func_a` costs 5 a call all told. See
//! `fixtures/gen_proftest.py`.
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
        let path = std::env::temp_dir().join(format!("volamos-profile-e2e-{tag}-{pid}-{n}"));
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
    dir: TempDir,
}

impl Run {
    fn stderr(&self) -> String {
        String::from_utf8_lossy(&self.output.stderr).into_owned()
    }

    fn file(&self, name: &str) -> String {
        fs::read_to_string(self.dir.path().join(name))
            .unwrap_or_else(|e| panic!("no {name}: {e}\nstderr: {}", self.stderr()))
    }
}

fn run(flags: &[&str], fixture: &str) -> Run {
    let dir = TempDir::new("run");
    let output = Command::new(env!("CARGO_BIN_EXE_volamos"))
        .env("HOME", dir.path())
        .current_dir(dir.path())
        .args(flags)
        .arg(format!("{FIXTURES}/{fixture}"))
        .output()
        .expect("failed to run volamos");
    Run { output, dir }
}

/// The lines of the callgrind block `fn=<name>` that follow the `fn=` line,
/// up to the blank line.
fn block<'a>(callgrind: &'a str, name: &str) -> Vec<&'a str> {
    callgrind
        .split("\n\n")
        .filter(|b| b.lines().any(|l| l == format!("fn={name}")))
        .flat_map(|b| b.lines())
        .collect()
}

#[test]
fn profile_counts_each_function_self_and_inclusive() {
    let run = run(&["--profile", "prof.cg"], "proftest");
    assert_eq!(run.output.status.code(), Some(0), "{}", run.stderr());
    let stderr = run.stderr();
    assert!(
        stderr.contains("profile: 27 instructions, by function (instructions)"),
        "{stderr}"
    );
    // The table: self%, self, inclusive, calls, name.
    let row = |name: &str| {
        stderr
            .lines()
            .find(|l| l.ends_with(&format!("  {name}")))
            .unwrap_or_else(|| panic!("no row for {name}: {stderr}"))
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    };
    assert_eq!(row("start"), "volamos: 44.4% 12 27 1 start");
    assert_eq!(row("func_a"), "volamos: 33.3% 9 15 3 func_a");
    assert_eq!(row("func_b"), "volamos: 22.2% 6 6 3 func_b");
}

#[test]
fn the_callgrind_file_has_self_cost_per_line_and_the_call_graph() {
    let run = run(&["--profile", "prof.cg"], "proftest");
    let cg = run.file("prof.cg");
    assert!(cg.starts_with("# callgrind format\nversion: 1\n"), "{cg}");
    assert!(cg.contains("\nevents: Instructions\n"), "{cg}");
    assert!(cg.contains("\nsummary: 27\n"), "{cg}");

    // Self cost by source line: `start`'s loop body ran 3 times.
    let start = block(&cg, "start");
    for line in ["10 1", "11 3", "12 3", "13 3", "14 1", "15 1"] {
        assert!(start.contains(&line), "start lacks {line}: {start:?}");
    }
    // `func_a` was called 3 times from `start`, for 15 instructions all told.
    assert!(start.contains(&"cfn=func_a"), "{start:?}");
    assert!(start.contains(&"calls=3 20"), "{start:?}");
    // The call is attributed to the line of the `bsr` that made it.
    assert!(start.contains(&"11 15"), "{start:?}");
    let func_a = block(&cg, "func_a");
    assert!(func_a.contains(&"cfn=func_b"), "{func_a:?}");
    assert!(func_a.contains(&"calls=3 30"), "{func_a:?}");
    assert!(func_a.contains(&"20 6"), "{func_a:?}");
    // The file names are the ones the LINE block gives.
    assert!(cg.contains("fl=WORK:proftest.s\n"), "{cg}");
}

#[test]
fn under_clock_mhz_costs_carry_cycles_that_add_up_to_the_exit_report() {
    let run = run(&["--clock-mhz", "25", "--profile", "prof.cg"], "proftest");
    assert_eq!(run.output.status.code(), Some(0), "{}", run.stderr());
    let cg = run.file("prof.cg");
    assert!(cg.contains("\nevents: Instructions Cycles\n"), "{cg}");
    let summary = cg
        .lines()
        .find_map(|l| l.strip_prefix("summary: "))
        .expect("a summary");
    let (instructions, cycles) = summary.split_once(' ').expect("two costs");
    assert_eq!(instructions, "27");
    // The same total as the --clock-mhz report's own.
    assert!(
        run.stderr().contains(&format!("{cycles} emulated cycles")),
        "{cycles}: {}",
        run.stderr()
    );
    // And the self costs of the functions add up to it.
    let table_cycles: u64 = run
        .stderr()
        .lines()
        .filter(|l| l.contains("start") || l.contains("func_"))
        .filter(|l| l.contains('%'))
        .map(|l| l.split_whitespace().nth(2).unwrap().parse::<u64>().unwrap())
        .sum();
    assert_eq!(table_cycles.to_string(), cycles);
}

#[test]
fn the_jit_is_turned_off_for_a_profile_and_the_counts_do_not_change() {
    let run = run(&["--jit", "--profile", "prof.cg"], "proftest");
    assert_eq!(run.output.status.code(), Some(0), "{}", run.stderr());
    assert!(
        run.stderr().contains("profile: 27 instructions"),
        "{}",
        run.stderr()
    );
}

#[test]
fn a_binary_without_symbols_is_profiled_by_hunk_and_offset() {
    let run = run(&["--profile", "prof.cg"], "hello");
    assert_eq!(run.output.status.code(), Some(0), "{}", run.stderr());
    let cg = run.file("prof.cg");
    assert!(cg.contains("fn=hunk0+0x0\n"), "{cg}");
    // The library call is listed, not charged cycles.
    assert!(
        run.stderr()
            .contains("1 library calls, in no emulated time: dos.library/PutStr x1"),
        "{}",
        run.stderr()
    );
}

#[test]
fn coverage_lists_every_line_with_how_often_it_ran() {
    let run = run(&["--coverage", "cov.info"], "proftest");
    assert_eq!(run.output.status.code(), Some(0), "{}", run.stderr());
    assert_eq!(
        run.file("cov.info"),
        "TN:\nSF:WORK:proftest.s\n\
         DA:10,1\nDA:11,3\nDA:12,3\nDA:13,3\nDA:14,1\nDA:15,1\n\
         DA:20,3\nDA:21,3\nDA:22,3\nDA:30,3\nDA:31,3\n\
         LF:11\nLH:11\nend_of_record\n"
    );
}

#[test]
fn a_binary_without_line_info_has_nothing_to_cover_and_says_so() {
    let run = run(&["--coverage", "cov.info"], "hello");
    assert_eq!(run.output.status.code(), Some(0), "{}", run.stderr());
    assert!(
        run.stderr().contains("has no LINE debug info"),
        "{}",
        run.stderr()
    );
    assert_eq!(run.file("cov.info"), "");
}

#[test]
fn profile_and_coverage_can_be_asked_for_together() {
    let run = run(
        &["--profile", "prof.cg", "--coverage", "cov.info"],
        "proftest",
    );
    assert_eq!(run.output.status.code(), Some(0), "{}", run.stderr());
    assert!(run.file("prof.cg").contains("fn=func_a\n"));
    assert!(run.file("cov.info").contains("DA:22,3\n"));
}

#[test]
fn without_the_flags_nothing_is_written_and_the_run_is_unchanged() {
    let run = run(&[], "proftest");
    assert_eq!(run.output.status.code(), Some(0), "{}", run.stderr());
    assert!(!run.stderr().contains("profile"), "{}", run.stderr());
    assert!(
        fs::read_dir(run.dir.path())
            .expect("read dir")
            .next()
            .is_none(),
        "no files expected"
    );
}

#[test]
fn an_unwritable_output_path_is_a_note_not_a_failure() {
    let dir = TempDir::new("unwritable");
    let output = Command::new(env!("CARGO_BIN_EXE_volamos"))
        .env("HOME", dir.path())
        .current_dir(dir.path())
        .arg("--profile")
        .arg(dir.path().join("no-such-dir").join("p.cg"))
        .arg(format!("{FIXTURES}/proftest"))
        .output()
        .expect("failed to run volamos");
    assert_eq!(output.status.code(), Some(0));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("--profile"), "{stderr}");
}

#[test]
fn profiling_together_with_sanitize_sees_the_same_instructions() {
    let run = run(&["--sanitize", "--profile", "prof.cg"], "proftest");
    assert_eq!(run.output.status.code(), Some(0), "{}", run.stderr());
    assert!(
        run.stderr().contains("profile: 27 instructions"),
        "{}",
        run.stderr()
    );
}
