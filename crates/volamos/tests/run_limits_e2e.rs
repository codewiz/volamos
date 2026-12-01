//! End-to-end tests for `--timeout` and `--max-instructions` (issue
//! #453): both stop a guest that never makes a library call
//! (`fixtures/looper`, an endless `BRA` to itself), say where it was,
//! and exit 97; `--timeout` also ends a guest blocked reading the
//! console (`fixtures/rawtest`, whose stdin is held open and never
//! written). Each run happens in its own temp directory, used as `$HOME`
//! and the working directory, so no developer's `.volamos` leaks in.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures");

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("volamos-limits-e2e-{tag}-{pid}-{n}"));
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

fn volamos(dir: &TempDir, flags: &[&str], fixture: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_volamos"));
    command
        .env("HOME", dir.path())
        .current_dir(dir.path())
        .args(flags)
        .arg(format!("{FIXTURES}/{fixture}"));
    command
}

fn run(flags: &[&str], fixture: &str) -> Output {
    let dir = TempDir::new("run");
    volamos(&dir, flags, fixture)
        .output()
        .expect("failed to run volamos")
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn max_instructions_stops_a_call_free_loop_with_exit_97() {
    let output = run(&["--max-instructions", "2M"], "looper");
    assert_eq!(output.status.code(), Some(97), "{}", stderr(&output));
    let stderr = stderr(&output);
    assert!(
        stderr.contains("instruction limit reached (2000000 instructions), at 0x"),
        "{stderr}"
    );
}

#[test]
fn timeout_stops_a_call_free_loop_with_exit_97() {
    let start = Instant::now();
    let output = run(&["--timeout", "0.3"], "looper");
    assert_eq!(output.status.code(), Some(97), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("timed out after 0.3s ("),
        "{}",
        stderr(&output)
    );
    assert!(start.elapsed() < Duration::from_secs(20));
}

/// Issue #471: a guest that is running, slowly, is stopped by `--timeout`
/// with its location, never as "blocked in a library call". `--sanitize
/// --sanitize-uninit` is the slowest way to run: one-instruction batches
/// with shadow work around each. The old elapsed-time watchdog killed
/// such a run whenever `LIMIT_CHECK_BATCH` instructions outlasted its
/// grace, which this test can't force deterministically (it depends on
/// the host's speed); what it does pin is that the slow configuration
/// gets the running-guest report.
#[test]
fn timeout_reports_the_location_of_a_slow_sanitized_loop() {
    let start = Instant::now();
    let output = run(
        &["--sanitize", "--sanitize-uninit", "--timeout", "0.3"],
        "looper",
    );
    let stderr = stderr(&output);
    assert_eq!(output.status.code(), Some(97), "{stderr}");
    assert!(stderr.contains("timed out after 0.3s ("), "{stderr}");
    assert!(!stderr.contains("blocked in a library call"), "{stderr}");
    assert!(start.elapsed() < Duration::from_secs(20));
}

#[test]
fn timeout_ends_a_guest_blocked_reading_the_console() {
    let dir = TempDir::new("blocked");
    let start = Instant::now();
    let mut child = volamos(&dir, &["--timeout", "0.3"], "rawtest")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn volamos");
    // Held open, never written: the guest's Read never returns.
    let stdin = child.stdin.take();
    let output = child.wait_with_output().expect("wait for volamos");
    drop(stdin);
    assert_eq!(output.status.code(), Some(97), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("blocked in a library call"),
        "{}",
        stderr(&output)
    );
    assert!(start.elapsed() < Duration::from_secs(20));
}

#[test]
fn a_program_inside_its_limits_is_unaffected() {
    let output = run(&["--timeout", "60", "--max-instructions", "1G"], "hello");
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(output.stdout, b"Hello from volamos\n");
}

#[test]
fn the_config_keys_set_the_limits() {
    let dir = TempDir::new("config");
    fs::write(
        dir.path().join(".volamos"),
        "MAX_INSTRUCTIONS=1M\nTIMEOUT=60\n",
    )
    .unwrap();
    let output = volamos(&dir, &[], "looper").output().unwrap();
    assert_eq!(output.status.code(), Some(97), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("(1000000 instructions)"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn a_bad_limit_is_a_usage_error() {
    for flags in [["--timeout", "0"], ["--max-instructions", "lots"]] {
        let output = run(&flags, "hello");
        assert_eq!(output.status.code(), Some(2), "{flags:?}");
    }
}

#[test]
fn a_limit_exits_97_even_when_the_sanitizer_found_something() {
    // fixtures/nullspin writes through NULL before it spins: the
    // sanitizer reports it, and its exit code (99) must not hide that
    // the run never finished.
    let output = run(
        &["--sanitize-lowmem", "--max-instructions", "1M"],
        "nullspin",
    );
    let stderr = stderr(&output);
    assert!(stderr.contains("1 violation(s)"), "{stderr}");
    assert!(stderr.contains("(1000000 instructions)"), "{stderr}");
    assert_eq!(output.status.code(), Some(97), "{stderr}");
}
