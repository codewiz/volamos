//! End-to-end tests for `--report-json FILE` (issue #458): the machine-readable
//! report written at exit. Each run happens in its own temp directory, used as
//! `$HOME` and the working directory, so no developer's `.volamos` leaks in.
//!
//! The file is checked for the fields a harness reads, as text: this crate has
//! no JSON parser, and the report writer's own unit tests cover the syntax.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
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
        let path = std::env::temp_dir().join(format!("volamos-report-e2e-{tag}-{pid}-{n}"));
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

/// What a run left: its process output and the report file, if any.
struct Run {
    output: Output,
    report: Option<String>,
}

impl Run {
    fn report(&self) -> &str {
        self.report.as_deref().unwrap_or_else(|| {
            panic!(
                "no report written; stderr: {}",
                String::from_utf8_lossy(&self.output.stderr)
            )
        })
    }

    fn stderr(&self) -> String {
        String::from_utf8_lossy(&self.output.stderr).into_owned()
    }
}

fn command(dir: &TempDir, flags: &[&str], program: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_volamos"));
    command
        .env("HOME", dir.path())
        .current_dir(dir.path())
        .arg("--report-json")
        .arg(dir.path().join("report.json"))
        .args(flags)
        .arg(program);
    command
}

fn run_program(flags: &[&str], program: &str) -> Run {
    let dir = TempDir::new("run");
    let output = command(&dir, flags, program)
        .stdin(Stdio::null())
        .output()
        .expect("failed to run volamos");
    let report = fs::read_to_string(dir.path().join("report.json")).ok();
    Run { output, report }
}

fn run(flags: &[&str], fixture: &str) -> Run {
    run_program(flags, &format!("{FIXTURES}/{fixture}"))
}

/// The text of the object that starts at `"name": {`, up to its closing
/// brace -- enough for a nested count, since the report indents two spaces
/// a level and has no braces inside strings here.
fn section<'a>(report: &'a str, name: &str) -> &'a str {
    let start = report
        .find(&format!("\"{name}\": {{"))
        .unwrap_or_else(|| panic!("no {name} object in:\n{report}"));
    let rest = &report[start..];
    let indent = report[..start].rsplit('\n').next().unwrap().len();
    let close = format!("\n{}}}", " ".repeat(indent));
    let end = rest.find(&close).expect("section is closed") + close.len();
    &rest[..end]
}

#[test]
fn a_normal_run_reports_its_outcome_and_configuration() {
    let run = run(&[], "hello");
    assert_eq!(run.output.status.code(), Some(0), "{}", run.stderr());
    // The guest's own output is untouched.
    assert_eq!(
        String::from_utf8_lossy(&run.output.stdout),
        "Hello from volamos\n"
    );
    let report = run.report();
    assert!(
        report.starts_with("{\n  \"schema_version\": 1,\n"),
        "{report}"
    );
    let outcome = section(report, "outcome");
    assert!(outcome.contains("\"reason\": \"normal\""), "{outcome}");
    assert!(outcome.contains("\"exit_code\": 0"), "{outcome}");
    assert!(outcome.contains("\"guest_exit_code\": 0"), "{outcome}");
    let config = section(report, "config");
    assert!(config.contains("\"cpu\": \"68000\""), "{config}");
    assert!(config.contains("hello\""), "{config}");
    // Nothing was asked for, so nothing is measured.
    assert!(report.contains("\"sanitizer\": null"), "{report}");
    assert!(report.contains("\"stack\": null"), "{report}");
    assert!(report.contains("\"clock\": null"), "{report}");
}

/// Wraps `code` in a one-hunk executable (see `exit_codes_e2e.rs`).
fn hunk(mut code: Vec<u8>) -> Vec<u8> {
    while !code.len().is_multiple_of(4) {
        code.push(0);
    }
    let longs = (code.len() / 4) as u32;
    let mut out = Vec::new();
    let mut long = |v: u32| out.extend_from_slice(&v.to_be_bytes());
    long(0x3F3); // HUNK_HEADER
    long(0); // no resident libraries
    long(1); // table size
    long(0); // first
    long(0); // last
    long(longs);
    long(0x3E9); // HUNK_CODE
    long(longs);
    out.extend_from_slice(&code);
    out.extend_from_slice(&0x3F2u32.to_be_bytes()); // HUNK_END
    out
}

/// Runs a hand-assembled guest made of `words`.
fn run_words(words: &[u16]) -> Run {
    let dir = TempDir::new("words");
    let program = dir.path().join("guest");
    fs::write(
        &program,
        hunk(words.iter().flat_map(|w| w.to_be_bytes()).collect()),
    )
    .expect("write the guest");
    let output = command(&dir, &[], program.to_str().expect("utf-8 path"))
        .stdin(Stdio::null())
        .output()
        .expect("failed to run volamos");
    let report = fs::read_to_string(dir.path().join("report.json")).ok();
    Run { output, report }
}

#[test]
fn the_guests_own_status_is_the_exit_code_and_the_guest_exit_code() {
    // moveq #5,d0 ; rts
    let run = run_words(&[0x7005, 0x4E75]);
    assert_eq!(run.output.status.code(), Some(5), "{}", run.stderr());
    let outcome = section(run.report(), "outcome");
    assert!(outcome.contains("\"reason\": \"normal\""), "{outcome}");
    assert!(outcome.contains("\"exit_code\": 5"), "{outcome}");
    assert!(outcome.contains("\"guest_exit_code\": 5"), "{outcome}");
}

#[test]
fn a_crash_is_a_runtime_error_with_the_diagnostic_and_no_guest_status() {
    // dc.w $4AFC: ILLEGAL, which volamos reports rather than runs.
    let run = run_words(&[0x4AFC]);
    assert_eq!(run.output.status.code(), Some(98), "{}", run.stderr());
    let outcome = section(run.report(), "outcome");
    assert!(
        outcome.contains("\"reason\": \"runtime_error\""),
        "{outcome}"
    );
    assert!(outcome.contains("\"message\": \""), "{outcome}");
    assert!(outcome.contains("\"exit_code\": 98"), "{outcome}");
    assert!(outcome.contains("\"guest_exit_code\": null"), "{outcome}");
}

#[test]
fn low_memory_findings_are_counted_apart_from_the_other_detectors() {
    let run = {
        let dir = TempDir::new("lowmem");
        let output = command(
            &dir,
            &["--sanitize-lowmem"],
            &format!("{FIXTURES}/accesstest"),
        )
        .arg("null")
        .output()
        .expect("failed to run volamos");
        let report = fs::read_to_string(dir.path().join("report.json")).ok();
        Run { output, report }
    };
    assert_eq!(run.output.status.code(), Some(99), "{}", run.stderr());
    let report = run.report();
    let outcome = section(report, "outcome");
    assert!(outcome.contains("\"reason\": \"sanitizer\""), "{outcome}");
    assert!(outcome.contains("\"exit_code\": 99"), "{outcome}");
    // The guest itself returned 0: only the sanitizer made the run fail.
    assert!(outcome.contains("\"guest_exit_code\": 0"), "{outcome}");

    let sanitizer = section(report, "sanitizer");
    let detectors = section(sanitizer, "detectors");
    assert!(detectors.contains("\"low_memory\": true"), "{detectors}");
    assert!(detectors.contains("\"wild\": false"), "{detectors}");
    // A 4-byte write at 0 (two word writes on a 68000) and a read at 8:
    // three findings at two PCs.
    let low = section(sanitizer, "low_memory");
    assert!(low.contains("\"sites\": 2"), "{low}");
    assert!(low.contains("\"findings\": 3"), "{low}");
    assert!(low.contains("\"violations\": 3"), "{low}");
    for other in ["heap", "uninit", "return_address", "wild"] {
        let counts = section(sanitizer, other);
        assert!(counts.contains("\"violations\": 0"), "{other}: {counts}");
    }
    let total = section(sanitizer, "total");
    assert!(total.contains("\"violations\": 3"), "{total}");
    assert!(
        sanitizer.contains("\"site\": \"null_pointer\""),
        "{sanitizer}"
    );
    assert!(
        sanitizer.contains("\"kind\": \"invalid_write\""),
        "{sanitizer}"
    );
    assert!(sanitizer.contains("\"address\": 8"), "{sanitizer}");
    // The text report is still printed.
    assert!(
        run.stderr()
            .contains("sanitizer: 2 site(s), 3 violation(s)"),
        "{}",
        run.stderr()
    );
}

#[test]
fn wild_pointer_findings_count_as_wild_not_low_memory() {
    let dir = TempDir::new("wild");
    let output = command(
        &dir,
        &["--sanitize-wild", "--sanitize-lowmem"],
        &format!("{FIXTURES}/accesstest"),
    )
    .arg("wild")
    .output()
    .expect("failed to run volamos");
    assert_eq!(output.status.code(), Some(99));
    let report = fs::read_to_string(dir.path().join("report.json")).expect("report");
    let sanitizer = section(&report, "sanitizer");
    let wild = section(sanitizer, "wild");
    assert!(wild.contains("\"violations\": 1"), "{wild}");
    let low = section(sanitizer, "low_memory");
    assert!(low.contains("\"violations\": 0"), "{low}");
    assert!(sanitizer.contains("\"site\": \"unmapped\""), "{sanitizer}");
}

#[test]
fn a_clean_sanitized_run_has_zero_counts_not_null() {
    let run = run(&["--sanitize-lowmem", "--sanitize-wild"], "hello");
    assert_eq!(run.output.status.code(), Some(0), "{}", run.stderr());
    let sanitizer = section(run.report(), "sanitizer");
    assert!(
        section(sanitizer, "low_memory").contains("\"violations\": 0"),
        "{sanitizer}"
    );
    assert!(sanitizer.contains("\"list\": []"), "{sanitizer}");
}

#[test]
fn clock_mhz_reports_cycles_and_native_calls() {
    let run = run(&["--clock-mhz", "25"], "hello");
    assert_eq!(run.output.status.code(), Some(0), "{}", run.stderr());
    let clock = section(run.report(), "clock");
    assert!(clock.contains("\"clock_hz\": 25000000.0"), "{clock}");
    assert!(clock.contains("\"cycles\": "), "{clock}");
    assert!(!clock.contains("\"cycles\": 0,"), "{clock}");
    assert!(clock.contains("\"native_calls\": {"), "{clock}");
    assert!(clock.contains("\"function\": "), "{clock}");
    let config = section(run.report(), "config");
    assert!(config.contains("\"clock_mhz\": 25.0"), "{config}");
}

#[test]
fn stack_report_lists_the_stack_regions() {
    let run = run(&["--stack-report"], "hello");
    let report = run.report();
    assert!(!report.contains("\"stack\": null"), "{report}");
    assert!(report.contains("\"bytes_used\": "), "{report}");
    assert!(report.contains("\"bytes_total\": 65536"), "{report}");
}

#[test]
fn a_program_that_cannot_run_still_leaves_a_report() {
    let run = run_program(&[], "/no/such/program");
    assert_eq!(run.output.status.code(), Some(98));
    let report = run.report();
    let outcome = section(report, "outcome");
    assert!(
        outcome.contains("\"reason\": \"runtime_error\""),
        "{outcome}"
    );
    assert!(outcome.contains("/no/such/program"), "{outcome}");
    assert!(outcome.contains("\"exit_code\": 98"), "{outcome}");
    assert!(outcome.contains("\"guest_exit_code\": null"), "{outcome}");
}

#[test]
fn a_refused_configuration_leaves_a_report_too() {
    // A config file that does not parse is refused before the run has a
    // configuration to describe.
    let dir = TempDir::new("badconfig");
    let conf = dir.path().join("bad.conf");
    fs::write(&conf, "STACK=banana\n").expect("write the config");
    let output = command(
        &dir,
        &["--config", conf.to_str().expect("utf-8 path")],
        &format!("{FIXTURES}/hello"),
    )
    .output()
    .expect("failed to run volamos");
    assert_eq!(output.status.code(), Some(98));
    let report = fs::read_to_string(dir.path().join("report.json")).expect("report written");
    let outcome = section(&report, "outcome");
    assert!(
        outcome.contains("\"reason\": \"config_error\""),
        "{outcome}"
    );
    assert!(outcome.contains("banana"), "{outcome}");
    assert!(outcome.contains("\"exit_code\": 98"), "{outcome}");
    assert!(report.contains("\"config\": null"), "{report}");
}

#[test]
fn a_combination_the_run_refuses_is_a_runtime_error() {
    // JIT and --clock-mhz exclude each other; that is found once the
    // options are resolved, in `run`.
    let run = run(&["--jit", "--clock-mhz", "25"], "hello");
    assert_eq!(run.output.status.code(), Some(98), "{}", run.stderr());
    let outcome = section(run.report(), "outcome");
    assert!(
        outcome.contains("\"reason\": \"runtime_error\""),
        "{outcome}"
    );
    assert!(outcome.contains("cannot be combined"), "{outcome}");
}

#[test]
fn a_call_volamos_does_not_implement_names_the_function() {
    // move.l 4.w,a6 ; jsr -618(a6) (exec.library/AddMemList) ; rts
    let run = run_words(&[0x2C78, 0x0004, 0x4EAE, 0xFD96, 0x4E75]);
    assert_eq!(run.output.status.code(), Some(98), "{}", run.stderr());
    let outcome = section(run.report(), "outcome");
    assert!(
        outcome.contains("\"reason\": \"runtime_error\""),
        "{outcome}"
    );
    let detail = section(outcome, "detail");
    assert!(
        detail.contains("\"failure\": \"unimplemented_call\""),
        "{detail}"
    );
    assert!(detail.contains("\"library\": \"exec.library\""), "{detail}");
    assert!(detail.contains("\"function\": \"AddMemList\""), "{detail}");
    assert!(detail.contains("\"offset\": -618"), "{detail}");
}

#[test]
fn an_instruction_the_cpu_cannot_run_is_described_too() {
    let run = run_words(&[0x4AFC]); // ILLEGAL
    let detail = section(section(run.report(), "outcome"), "detail");
    assert!(
        detail.contains("\"failure\": \"unexpected_stop\""),
        "{detail}"
    );
    assert!(detail.contains("\"pc\": "), "{detail}");
}

#[test]
fn the_run_reports_its_wall_time_and_a_normal_run_has_no_detail() {
    let run = run(&[], "hello");
    let outcome = section(run.report(), "outcome");
    assert!(outcome.contains("\"detail\": null"), "{outcome}");
    let wall = outcome
        .lines()
        .find_map(|l| l.trim().strip_prefix("\"wall_seconds\": "))
        .expect("wall_seconds");
    let seconds: f64 = wall.trim_end_matches(',').parse().expect("a number");
    assert!((0.0..60.0).contains(&seconds), "{seconds}");
}

#[test]
fn a_limit_stop_is_reported_as_one() {
    let run = run(&["--max-instructions", "100k"], "looper");
    assert_eq!(run.output.status.code(), Some(97), "{}", run.stderr());
    let outcome = section(run.report(), "outcome");
    assert!(outcome.contains("\"reason\": \"limit\""), "{outcome}");
    assert!(outcome.contains("\"exit_code\": 97"), "{outcome}");
    // Where it stopped: the instruction limit, the count it had reached,
    // and the PC of the loop (`looper` is a `BRA` to itself).
    let detail = section(outcome, "detail");
    assert!(detail.contains("\"limit\": \"instructions\""), "{detail}");
    assert!(detail.contains("\"instructions\": 100000"), "{detail}");
    assert!(detail.contains("\"pc\": "), "{detail}");
    assert!(
        section(run.report(), "config").contains("\"max_instructions\": 100000"),
        "{}",
        run.report()
    );
}

#[test]
fn an_unwritable_report_path_does_not_change_the_run() {
    let dir = TempDir::new("unwritable");
    let output = Command::new(env!("CARGO_BIN_EXE_volamos"))
        .env("HOME", dir.path())
        .current_dir(dir.path())
        .arg("--report-json")
        .arg(dir.path().join("no-such-dir").join("report.json"))
        .arg(format!("{FIXTURES}/hello"))
        .output()
        .expect("failed to run volamos");
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "Hello from volamos\n"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("--report-json"), "{stderr}");
}

#[test]
fn a_guest_blocked_in_a_host_call_that_timeout_ends_leaves_a_forced_report() {
    // `rawtest` reads the console, and stdin is held open and never written,
    // so the guest never reaches the CPU's limit check: the watchdog ends
    // the process itself, from a thread, without returning to `main`.
    let dir = TempDir::new("blocked");
    let mut child = command(&dir, &["--timeout", "0.3"], &format!("{FIXTURES}/rawtest"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn volamos");
    let stdin = child.stdin.take();
    let output = child.wait_with_output().expect("wait for volamos");
    drop(stdin);
    assert_eq!(output.status.code(), Some(97));
    let report = fs::read_to_string(dir.path().join("report.json")).expect("report written");
    let outcome = section(&report, "outcome");
    assert!(outcome.contains("\"reason\": \"forced\""), "{outcome}");
    assert!(outcome.contains("\"exit_code\": 97"), "{outcome}");
    assert!(
        section(&report, "config").contains("\"timeout_seconds\": 0.3"),
        "{report}"
    );
}

#[cfg(unix)]
#[test]
fn a_run_ended_by_sigterm_still_writes_its_outcome_and_configuration() {
    let dir = TempDir::new("sigterm");
    let child = command(&dir, &[], &format!("{FIXTURES}/looper"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("failed to spawn volamos");
    // See signal_e2e's STARTUP_GRACE: a signal sent before the handlers are
    // installed takes the default disposition and no report is written.
    std::thread::sleep(std::time::Duration::from_millis(1500));
    let status = Command::new("kill")
        .args(["-s", "TERM", &child.id().to_string()])
        .status()
        .expect("failed to run kill");
    assert!(status.success());
    let status = {
        let mut child = child;
        child.wait().expect("wait")
    };
    use std::os::unix::process::ExitStatusExt;
    assert_eq!(status.code(), Some(143), "{status:?} {:?}", status.signal());
    let report = fs::read_to_string(dir.path().join("report.json")).expect("report written");
    let outcome = section(&report, "outcome");
    assert!(outcome.contains("\"reason\": \"forced\""), "{outcome}");
    assert!(outcome.contains("\"exit_code\": 143"), "{outcome}");
    assert!(outcome.contains("\"guest_exit_code\": null"), "{outcome}");
    // The guest was still running: only what was known before it started.
    assert!(section(&report, "config").contains("looper"), "{report}");
    assert!(report.contains("\"sanitizer\": null"), "{report}");
    assert!(report.contains("\"clock\": null"), "{report}");
}
