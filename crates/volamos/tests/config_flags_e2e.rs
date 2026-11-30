//! End-to-end tests of the real `volamos` binary for the flags that
//! choose config files and generate shell integration (issue #457):
//! `--config FILE`, `--no-config`, `--completions SHELL` and
//! `--man-page`.
//!
//! Each config test copies `fixtures/hello` into its own temp directory
//! beside a `.volamos` that can't be parsed, so an ordinary run fails
//! (exit 98) and a run that skips that file succeeds. `$HOME` and the
//! working directory point at the same temp directory, so no real
//! `~/.volamos` or `./.volamos` takes part.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

const HELLO_PATH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/hello");

/// volamos's own exit code for a run that failed before the guest ran.
const RUNTIME_ERROR: i32 = 98;

/// A unique temp directory, removed on drop.
struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("volamos-config-e2e-{tag}-{pid}-{n}"));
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

/// A temp directory holding `hello` and a `.volamos` beside it that
/// fails to parse.
fn hello_beside_a_broken_config(tag: &str) -> TempDir {
    let dir = TempDir::new(tag);
    fs::copy(HELLO_PATH, dir.path().join("hello")).expect("copy hello");
    fs::write(dir.path().join(".volamos"), "STACK=notanumber\n").unwrap();
    dir
}

fn volamos(dir: &TempDir, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_volamos"))
        .env("HOME", dir.path())
        .current_dir(dir.path())
        .args(args)
        .output()
        .expect("failed to run the volamos binary")
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn the_usual_lookup_reads_the_program_dir_config() {
    let dir = hello_beside_a_broken_config("lookup");
    let hello = dir.path().join("hello");
    let output = volamos(&dir, &[hello.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(RUNTIME_ERROR));
    assert!(
        stderr(&output).contains("notanumber"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn no_config_skips_every_config_file() {
    let dir = hello_beside_a_broken_config("no-config");
    let hello = dir.path().join("hello");
    let output = volamos(&dir, &["--no-config", hello.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(String::from_utf8_lossy(&output.stdout).contains("Hello from volamos"));
}

#[test]
fn config_reads_only_the_named_file() {
    let dir = hello_beside_a_broken_config("config");
    let hello = dir.path().join("hello");
    let conf = dir.path().join("run.conf");
    fs::write(&conf, "STACK=8K\n").unwrap();
    let output = volamos(
        &dir,
        &[
            "--config",
            conf.to_str().unwrap(),
            "--stack-report",
            hello.to_str().unwrap(),
        ],
    );
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("/8192 bytes used"),
        "the named file's STACK applies: {}",
        stderr(&output)
    );
}

#[test]
fn a_missing_config_file_is_an_error() {
    let dir = TempDir::new("missing");
    let output = volamos(&dir, &["--config", "absent.conf", HELLO_PATH]);
    assert_eq!(output.status.code(), Some(RUNTIME_ERROR));
    assert!(
        stderr(&output).contains("config file absent.conf doesn't exist"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn completions_and_man_page_need_no_program() {
    let dir = TempDir::new("generate");
    let bash = volamos(&dir, &["--completions", "bash"]);
    assert_eq!(bash.status.code(), Some(0), "{}", stderr(&bash));
    assert!(String::from_utf8_lossy(&bash.stdout).contains("complete -F _volamos_args"));

    let man = volamos(&dir, &["--man-page"]);
    assert_eq!(man.status.code(), Some(0), "{}", stderr(&man));
    assert!(String::from_utf8_lossy(&man.stdout).contains(".TH volamos 1"));
}

#[test]
fn completions_refuses_a_program_alongside() {
    let dir = TempDir::new("generate-with-program");
    let output = volamos(&dir, &["--completions", "bash", HELLO_PATH]);
    assert_eq!(output.status.code(), Some(2), "a clap usage error");
}
