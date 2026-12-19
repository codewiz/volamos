//! Redirection in the command string of `System()`/`SystemTagList()` and `Execute()`
//! (issue #637), with `fixtures/sysredir` (the caller) and `fixtures/redirchild` (a command
//! that prints its arguments, copies its input to its output with an `in: ` prefix, and
//! writes `err` to its error stream). `SystemTagList`'s autodoc: "Normal Shell
//! command-line parsing will be done including redirection on 'command'".

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "volamos-system-redirect-e2e-{tag}-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).unwrap();
        Scratch(path)
    }

    fn file(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Runs `sysredir MODE COMMAND` with `OUT:` over `dir`, no standard input. Returns what
/// it printed and the command's error stream, which is the console (stdout), and
/// what the run said on stderr.
fn run(dir: &Path, mode: &str, command: &str) -> (String, String) {
    let fixtures = format!("{}/../../fixtures", env!("CARGO_MANIFEST_DIR"));
    let output = Command::new(env!("CARGO_BIN_EXE_volamos"))
        .args(["--cpu", "68020"])
        .arg("-V")
        .arg(format!("FIX:{fixtures}"))
        .arg("-V")
        .arg(format!("OUT:{}", dir.display()))
        .args(["--path", "FIX:"])
        .arg(format!("{fixtures}/sysredir"))
        .args([mode, command])
        .stdin(Stdio::null())
        .output()
        .expect("failed to run volamos");
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn read(path: PathBuf) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

#[test]
fn output_redirection_writes_the_file_and_the_error_stream_stays_the_callers() {
    let dir = Scratch::new("out");
    let (stdout, _) = run(&dir.0, "sync", "redirchild hi >OUT:o.txt");
    assert_eq!(read(dir.file("o.txt")), "args: [hi]\n");
    // Its output is in the file and none of it on the console, but its error
    // stream, which `>` does not redirect, is the console.
    assert_eq!(stdout, "err\nsync rc=0\n");
}

#[test]
fn input_redirection_feeds_the_command_and_its_return_code_comes_back() {
    let dir = Scratch::new("in");
    std::fs::write(dir.file("in.txt"), "one\ntwo\n").unwrap();
    let (stdout, _) = run(&dir.0, "sync", "redirchild <OUT:in.txt >OUT:o.txt");
    assert_eq!(read(dir.file("o.txt")), "args:\nin: one\nin: two\n");
    assert_eq!(
        stdout, "err\nsync rc=2\n",
        "the return code is the line count"
    );
}

#[test]
fn double_arrow_appends_and_a_single_one_truncates() {
    let dir = Scratch::new("append");
    run(&dir.0, "sync", "redirchild a >>OUT:o.txt");
    run(&dir.0, "sync", "redirchild b>>OUT:o.txt");
    assert_eq!(read(dir.file("o.txt")), "args: [a]\nargs: [b]\n");
    run(&dir.0, "sync", "redirchild c > OUT:o.txt");
    assert_eq!(read(dir.file("o.txt")), "args: [c]\n");
}

#[test]
fn nil_discards_the_output_and_a_quoted_operator_is_an_argument() {
    let dir = Scratch::new("nil");
    let (stdout, _) = run(&dir.0, "sync", "redirchild x >NIL:");
    assert_eq!(stdout, "err\nsync rc=0\n");
    run(&dir.0, "sync", r#"redirchild "a>b" >OUT:o.txt"#);
    assert_eq!(read(dir.file("o.txt")), "args: [a>b]\n");
}

#[test]
fn an_asynchronous_command_is_redirected_too() {
    let dir = Scratch::new("async");
    let (stdout, _) = run(&dir.0, "async", "redirchild hi >OUT:o.txt");
    assert!(stdout.contains("async rc=0"), "{stdout}");
    assert_eq!(read(dir.file("o.txt")), "args: [hi]\n");
}

#[test]
fn execute_redirects_and_reports_that_the_command_ran() {
    let dir = Scratch::new("execute");
    let (stdout, _) = run(&dir.0, "execute", "redirchild hi >OUT:o.txt");
    assert!(stdout.contains("execute rc=-1"), "{stdout}");
    assert_eq!(read(dir.file("o.txt")), "args: [hi]\n");
}

#[test]
fn a_redirection_that_cannot_be_made_fails_the_call() {
    let dir = Scratch::new("fail");
    // No name after the operator: ERROR_REQUIRED_ARG_MISSING (116).
    let (stdout, _) = run(&dir.0, "sync", "redirchild >");
    assert_eq!(stdout, "sync rc=-1\nIoErr 116\n");
    // An input file that is not there: ERROR_OBJECT_NOT_FOUND (205).
    let (stdout, _) = run(&dir.0, "sync", "redirchild <OUT:nofile");
    assert_eq!(stdout, "sync rc=-1\nIoErr 205\n");
}
