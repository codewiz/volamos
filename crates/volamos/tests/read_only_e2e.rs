//! End-to-end tests for `--read-only NAME` and the `.volamos` key
//! `READ_ONLY` (issue #455), driven through `fixtures/filetest`, which
//! creates `TEST:out.txt`, writes it, reads it back and prints it --
//! or prints `ERR` and exits 1 if the `Open(MODE_NEWFILE)` fails. See
//! `fixtures/gen_filetest.py`.
//!
//! Each test runs in its own temp directory, used as `$HOME` and the
//! working directory, so no developer's own `.volamos` can leak in;
//! `TEST:` is a `vol` subdirectory of it.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

const FILETEST_PATH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/filetest");

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("volamos-ro-e2e-{tag}-{pid}-{n}"));
        fs::create_dir_all(path.join("vol")).expect("create temp dir");
        TempDir { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn vol(&self) -> PathBuf {
        self.path.join("vol")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Runs `filetest` with `TEST:` on the temp dir's `vol` and `flags`.
fn run(dir: &TempDir, flags: &[&str]) -> Output {
    let volume = format!("TEST:{}", dir.vol().display());
    Command::new(env!("CARGO_BIN_EXE_volamos"))
        .env("HOME", dir.path())
        .current_dir(dir.path())
        .args(["-V", &volume])
        .args(flags)
        .arg(FILETEST_PATH)
        .output()
        .expect("failed to run volamos")
}

#[test]
fn a_writable_volume_takes_the_file() {
    let dir = TempDir::new("writable");
    let output = run(&dir, &[]);
    assert_eq!(output.status.code(), Some(0));
    assert!(dir.vol().join("out.txt").is_file());
}

#[test]
fn a_read_only_volume_refuses_to_create_it() {
    for name in ["TEST", "test:"] {
        let dir = TempDir::new("read-only");
        let output = run(&dir, &["--read-only", name]);
        assert_eq!(output.status.code(), Some(1), "--read-only {name}");
        assert_eq!(output.stdout, b"ERR\n");
        assert!(!dir.vol().join("out.txt").exists());
    }
}

#[test]
fn the_config_key_makes_it_read_only_too() {
    let dir = TempDir::new("config");
    fs::write(dir.path().join(".volamos"), "READ_ONLY=TEST\n").unwrap();
    let output = run(&dir, &[]);
    assert_eq!(output.status.code(), Some(1));
    assert!(!dir.vol().join("out.txt").exists());
}

#[test]
fn an_unknown_or_malformed_name_is_an_error() {
    let dir = TempDir::new("unknown");
    let output = run(&dir, &["--read-only", "NOPE"]);
    assert_eq!(output.status.code(), Some(98));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("NOPE"), "{stderr}");

    let output = run(&dir, &["--read-only", "TEST:sub"]);
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("--read-only"), "{stderr}");
}
