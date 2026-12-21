//! `ReadArgs`' help prompt (issue #203): a command line of a single `?` prints the template and
//! `": "` and reads a new command line from the input, as Kickstart 3.1 does (measured in
//! Copperline with a program reading the same template: the same five cases, with the same text).
//! `fixtures/readargs_help` reads `NAME/A,COUNT/K/N,FLAG/S` and prints `NAME=<name>`, or `failed`
//! and exits with `IoErr()`.

use std::io::Write;
use std::process::{Command, Stdio};

const PROMPT: &str = "NAME/A,COUNT/K/N,FLAG/S: ";

fn run(arg: &str, input: &str) -> (String, Option<i32>) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_volamos"))
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/readargs_help"
        ))
        .arg(arg)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to run volamos");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        output.status.code(),
    )
}

#[test]
fn an_ordinary_command_line_is_not_prompted_for() {
    assert_eq!(run("hello", ""), ("NAME=hello\n".to_string(), Some(0)));
}

#[test]
fn a_question_mark_prints_the_template_and_reads_the_answer() {
    assert_eq!(
        run("?", "world count 3\n"),
        (format!("{PROMPT}NAME=world\n"), Some(0))
    );
}

#[test]
fn a_second_question_mark_prompts_again() {
    assert_eq!(
        run("?", "?\nbob\n"),
        (format!("{PROMPT}{PROMPT}NAME=bob\n"), Some(0))
    );
}

#[test]
fn an_empty_answer_or_no_input_is_an_empty_command_line() {
    // ERROR_REQUIRED_ARG_MISSING (116): NAME/A has nothing.
    for input in ["\n", ""] {
        assert_eq!(
            run("?", input),
            (format!("{PROMPT}failed\n"), Some(116)),
            "input {input:?}"
        );
    }
}
