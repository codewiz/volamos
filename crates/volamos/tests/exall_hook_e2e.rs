//! End-to-end test of `ExAll`'s `eac_MatchFunc` (issue #522) with
//! `fixtures/exalltest`: a hook that keeps files and drops directories and
//! names starting with `b`. (A scan that takes several calls is covered by
//! the unit tests in `dosexall.rs`; real FFS does not cope with the tiny
//! buffer that would take.)

use std::fs;
use std::path::PathBuf;
use std::process::Command;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures");

#[test]
fn a_guest_hook_filters_an_exall_scan() {
    let dir: PathBuf =
        std::env::temp_dir().join(format!("volamos-exall-hook-e2e-{}", std::process::id()));
    let scanned = dir.join("d");
    fs::create_dir_all(scanned.join("sub")).unwrap();
    for name in ["a.txt", "b.dat", "c.txt"] {
        fs::write(scanned.join(name), b"x").unwrap();
    }

    let output = Command::new(env!("CARGO_BIN_EXE_volamos"))
        .env("HOME", &dir)
        .current_dir(&dir)
        .arg("-V")
        .arg(format!("TEST:{}", dir.display()))
        .arg(format!("{FIXTURES}/exalltest"))
        .output()
        .expect("failed to run volamos");
    let _ = fs::remove_dir_all(&dir);

    assert!(
        output.status.success(),
        "volamos failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    // The two files the hook keeps, in listing order, and four calls: one
    // per entry.
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "a.txt\nc.txt\ncalls=4\n"
    );
}
