//! End-to-end tests for `--date`, `--date-advance`, `DATE`/`DATE_ADVANCE`
//! and `SOURCE_DATE_EPOCH` (issue #454), with `fixtures/datetest`, which
//! writes two `DateStamp`s 100 ms apart and `ReadBattClock()` to stdout as
//! seven big-endian longwords. Each run happens in its own temp directory,
//! used as `$HOME` and the working directory, so no developer's `.volamos`
//! leaks in; `TZ` is a zone far from UTC to show the pinned clock ignores it.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures");

/// 2023-11-14T22:13:20Z.
const EPOCH: &str = "1700000000";
/// That instant as `(ds_Days, ds_Minute, ds_Tick)` and as seconds since
/// 1978-01-01 (what `ReadBattClock` returns), in UTC.
const STAMP: [u32; 3] = [16753, 22 * 60 + 13, 20 * 50];
const BATT: u32 = 1_700_000_000 - (8 * 365 + 2) * 86_400;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new() -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("volamos-date-e2e-{}-{n}", std::process::id()));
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

fn run_in(dir: &TempDir, flags: &[&str], env: &[(&str, &str)]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_volamos"));
    command
        .env("HOME", dir.path())
        .env("TZ", "Pacific/Auckland")
        .env_remove("SOURCE_DATE_EPOCH")
        .current_dir(dir.path())
        .args(flags)
        .arg(format!("{FIXTURES}/datetest"));
    for (key, value) in env {
        command.env(key, value);
    }
    command.output().expect("failed to run volamos")
}

fn run(flags: &[&str], env: &[(&str, &str)]) -> Output {
    run_in(&TempDir::new(), flags, env)
}

/// The fixture's seven longwords: stamp, stamp, battery clock.
fn clock(output: &Output) -> [u32; 7] {
    assert!(
        output.status.success(),
        "volamos failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout.len(), 28, "stdout: {:?}", output.stdout);
    let mut longs = [0; 7];
    for (long, bytes) in longs.iter_mut().zip(output.stdout.chunks(4)) {
        *long = u32::from_be_bytes(bytes.try_into().unwrap());
    }
    longs
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn date_freezes_the_clock_in_utc_whatever_the_host_zone() {
    let out = clock(&run(&["--date", "2023-11-14T22:13:20"], &[]));
    // Both DateStamps, 100 ms apart, are the date given; so is the
    // battery clock.
    assert_eq!(out[..3], STAMP);
    assert_eq!(out[3..6], STAMP);
    assert_eq!(out[6], BATT);
}

#[test]
fn date_takes_unix_seconds_too() {
    let out = clock(&run(&["--date", EPOCH], &[]));
    assert_eq!(out[..3], STAMP);
}

#[test]
fn source_date_epoch_is_the_default_and_date_wins_over_it() {
    let env = [("SOURCE_DATE_EPOCH", EPOCH)];
    assert_eq!(clock(&run(&[], &env))[..3], STAMP);
    let out = clock(&run(&["--date", "2023-11-14"], &env));
    assert_eq!(out[..3], [16753, 0, 0]);
    // An empty variable is not set: the host's clock, which is not 2023.
    let out = clock(&run(&[], &[("SOURCE_DATE_EPOCH", "")]));
    assert!(out[0] > 17_000, "days {}", out[0]);
}

#[test]
fn date_advance_starts_at_the_date_and_runs_on() {
    let out = clock(&run(
        &["--date", "2023-11-14T22:13:20", "--date-advance"],
        &[],
    ));
    // Starts at the date (within the first tick or two of the run) ...
    assert_eq!(out[..2], STAMP[..2]);
    assert!(
        (STAMP[2]..STAMP[2] + 5).contains(&out[2]),
        "tick {}",
        out[2]
    );
    // ... and Delay(5) is seen by the second stamp.
    assert!(out[5] >= out[2] + 5, "ticks {} then {}", out[2], out[5]);
}

#[test]
fn a_config_file_can_set_the_date() {
    let dir = TempDir::new();
    fs::write(dir.path().join(".volamos"), "DATE=2023-11-14T22:13:20\n").unwrap();
    assert_eq!(clock(&run_in(&dir, &[], &[]))[..3], STAMP);
    // The command line beats it.
    let out = clock(&run_in(&dir, &["--date", "2023-11-14"], &[]));
    assert_eq!(out[..3], [16753, 0, 0]);
}

#[test]
fn a_bad_date_is_refused_before_the_program_runs() {
    let out = run(&["--date", "next tuesday"], &[]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("--date"), "{}", stderr(&out));
    assert!(out.stdout.is_empty());

    let out = run(&[], &[("SOURCE_DATE_EPOCH", "2023-11-14")]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("SOURCE_DATE_EPOCH"),
        "{}",
        stderr(&out)
    );

    let out = run(&["--date-advance"], &[]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("--date-advance"), "{}", stderr(&out));
}
