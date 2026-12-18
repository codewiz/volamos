//! Guest-visible waiting follows emulated time under `--clock-mhz` (issue #629), with
//! `fixtures/clockdelay`: `Delay` and a second process's waits are read off
//! timer.device's E-clock, rounded to 50 ms. The output is the same on a real Kickstart
//! 3.1 (checked in Copperline on an A4000).

use std::process::Command;
use std::time::{Duration, Instant};

fn run(args: &[&str]) -> (String, String, Duration) {
    let started = Instant::now();
    let output = Command::new(env!("CARGO_BIN_EXE_volamos"))
        .args(["--cpu", "68020", "--clock-mhz", "25"])
        .arg(format!(
            "{}/../../fixtures/clockdelay",
            env!("CARGO_MANIFEST_DIR")
        ))
        .args(args)
        .output()
        .expect("failed to run volamos");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
        started.elapsed(),
    )
}

/// 3.5 s of `Delay` by the E-clock (1 s, 1.5 s and 2 s across two processes) takes the
/// host no real time at all: the clock jumps to each deadline.
#[test]
fn delays_pass_in_emulated_time_and_cost_the_host_nothing() {
    let (stdout, stderr, host_time) = run(&[]);
    assert_eq!(
        stdout,
        "E-clock 709379 Hz\n\
         child awake at 500 ms\n\
         main awake at 1000 ms\n\
         child done at 1500 ms\n\
         all done at 1500 ms\n\
         after Delay(100): 3500 ms\n",
        "stderr: {stderr}"
    );
    assert!(
        host_time < Duration::from_millis(3000),
        "3.5 s of guest waiting took {host_time:?} of host time"
    );
    // The skipped time is emulated cycles in the exit report: at least 3.5 s at 25 MHz.
    let cycles: u64 = stderr
        .lines()
        .find_map(|l| {
            l.strip_prefix("volamos: ")?
                .split(" emulated cycles")
                .next()?
                .parse()
                .ok()
        })
        .unwrap_or_else(|| panic!("no cycle total in: {stderr}"));
    assert!(cycles >= 87_500_000, "{cycles} cycles: {stderr}");
}

/// What a `Delay(50)` measures is the same on every run (the host's speed does not enter
/// into it), and a second of it, to within what the guest itself ran.
#[test]
fn a_delay_measures_the_same_on_every_run() {
    let ticks = |out: &str| -> u64 {
        out.split_whitespace()
            .nth(2)
            .and_then(|t| t.parse().ok())
            .unwrap_or_else(|| panic!("unexpected output: {out}"))
    };
    let (first, _, _) = run(&["exact"]);
    let (second, _, _) = run(&["exact"]);
    assert_eq!(first, second, "runs differ");
    let t = ticks(&first);
    assert!(
        (709_379..709_379 + 7_094).contains(&t),
        "{t} ticks: {first}"
    );
}
