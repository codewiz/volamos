//! `--gdbserver` driven by a real gdb: `m68k-amigaos-gdb --batch` runs a
//! session against `fixtures/gdbdemo` (see `fixtures/README.md`), and the
//! test reads what gdb printed.
//!
//! `gdbserver_e2e.rs` pins down the packets. This checks what they add up
//! to for the debugger people use: that its symbols land on the loaded
//! program, and that its own way of stepping (temporary breakpoints at
//! return addresses, single steps off a breakpoint) works out.
//!
//! It needs a gdb that reads hunk executables, which is not a tool this
//! repository can assume. So the test is ignored by default, and a plain
//! `cargo test` shows it as such. Run it where there is one:
//!
//! ```sh
//! cargo test -p volamos --test gdbserver_gdb_e2e -- --ignored
//! ```
//!
//! It takes the gdb `VOLAMOS_TEST_GDB` names, or `m68k-amigaos-gdb` from
//! the `PATH`, and fails when there is neither.

use std::io::{BufRead, BufReader, Read};
use std::path::PathBuf;
use std::process::{Command, Stdio};

const GDBDEMO: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/gdbdemo");

/// The gdb to test with, if there is one.
fn gdb() -> Option<PathBuf> {
    if let Some(named) = std::env::var_os("VOLAMOS_TEST_GDB") {
        return Some(PathBuf::from(named));
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join("m68k-amigaos-gdb"))
        .find(|candidate| candidate.is_file())
}

/// Runs `fixtures/gdbdemo` under `--gdbserver 0` and gdb's `commands`
/// against it, after `target remote`. Returns what gdb printed, what the
/// program printed, and volamos's exit code.
fn session(gdb: &PathBuf, commands: &[&str]) -> (String, String, Option<i32>) {
    run_session(gdb, GDBDEMO, true, &[], commands)
}

/// As [`session`] for `program`, which gdb is given as its file only if
/// `file_for_gdb`: without it, the symbols can only come from volamos.
fn run_session(
    gdb: &PathBuf,
    program: &str,
    file_for_gdb: bool,
    volamos_flags: &[&str],
    commands: &[&str],
) -> (String, String, Option<i32>) {
    let mut volamos = Command::new(env!("CARGO_BIN_EXE_volamos"))
        // No `~/.volamos` of whoever runs the test.
        .env_remove("HOME")
        .args(["--gdbserver", "0"])
        .args(volamos_flags)
        .arg(program)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run volamos");
    let mut stderr = BufReader::new(volamos.stderr.take().unwrap());
    let mut line = String::new();
    stderr.read_line(&mut line).unwrap();
    let addr = line
        .trim_end()
        .strip_prefix("volamos: gdbserver: waiting for gdb on ")
        .unwrap_or_else(|| panic!("unexpected first line on stderr: {line:?}"));

    let mut session = Command::new(gdb);
    session.args(["--batch", "-nx", "-ex", "set pagination off"]);
    session.args(["-ex", "set confirm off"]);
    session.args(["-ex", &format!("target remote {addr}")]);
    for command in commands {
        session.args(["-ex", command]);
    }
    if file_for_gdb {
        session.arg(program);
    }
    let out = session.stdin(Stdio::null()).output().expect("run gdb");
    let gdb_output = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let mut program_output = String::new();
    volamos
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut program_output)
        .unwrap();
    let code = volamos.wait().unwrap().code();
    (gdb_output, program_output, code)
}

#[test]
#[ignore = "needs m68k-amigaos-gdb: on the PATH, or named by VOLAMOS_TEST_GDB"]
fn gdb_breaks_steps_and_reads_data_in_a_program_with_debug_information() {
    let gdb = gdb().expect("no m68k-amigaos-gdb on the PATH and no VOLAMOS_TEST_GDB");

    let (output, program_output, code) = session(
        &gdb,
        &[
            "break main",
            "break triple",
            "continue",
            // Over a dos.library call: gdb steps into the vector, then
            // waits at the return address, which volamos returns to.
            "next",
            "next",
            "continue",
            "bt",
            "print initialized",
            "print uninitialized",
            "finish",
            "delete",
            "next",
            "next",
            "next",
            "print total",
            "print uninitialized",
            "info registers pc",
            "continue",
        ],
    );

    let expected = [
        // Symbols land on the loaded code: breakpoints by name stop there.
        "Breakpoint 1, main () at gdbdemo.c:",
        // The two `next`s: onto the PutStr line, then over the call.
        "PutStr(\"starting\\n\");",
        "for (int i = 1; i <= 3; i++) {",
        "Breakpoint 2, triple (n=1) at gdbdemo.c:",
        "#1  ",
        " in main () at gdbdemo.c:",
        // And on the loaded data and BSS.
        "$1 = 42",
        "$2 = 0",
        "Value returned is $3 = 3",
        // Two more passes of the loop, stepped by line.
        "$4 = 9",
        "$5 = 3",
        "<main+",
        "exited normally",
    ];
    let mut rest = output.as_str();
    for text in expected {
        let Some(at) = rest.find(text) else {
            panic!("{text:?} missing, or out of order, in gdb's output:\n{output}");
        };
        rest = &rest[at + text.len()..];
    }
    assert_eq!(program_output, "starting\ntotal=18 uninitialized=6\n");
    assert_eq!(code, Some(0));
}

#[test]
#[ignore = "needs m68k-amigaos-gdb: on the PATH, or named by VOLAMOS_TEST_GDB"]
fn gdb_given_no_file_gets_line_numbers_from_the_server() {
    let gdb = gdb().expect("no m68k-amigaos-gdb on the PATH and no VOLAMOS_TEST_GDB");
    let linetest = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/linetest");

    // `linetest` has `LINE` entries for its source lines 20, 25 and 30,
    // which gdb ignores in the hunk file itself.
    let (output, program_output, code) = run_session(
        &gdb,
        linetest,
        false,
        // The source is named `work:linetest.s`; gdb has to find it on the host.
        &[
            "-V",
            concat!("WORK:", env!("CARGO_MANIFEST_DIR"), "/../../fixtures"),
        ],
        &[
            "break linetest.s:25",
            "continue",
            "info line 30",
            "continue",
        ],
    );

    for text in [
        "Reading symbols from target:/volamos/program.elf",
        "Breakpoint 1 at 0x",
        "line 25.",
        "Breakpoint 1, ",
        "linetest.s:25",
        "Line 30 of ",
        "exited normally",
    ] {
        assert!(
            output.contains(text),
            "{text:?} missing in gdb's output:\n{output}"
        );
    }
    assert_eq!(program_output, "Hello from linetest\n");
    assert_eq!(code, Some(0));
}

#[test]
#[ignore = "needs m68k-amigaos-gdb: on the PATH, or named by VOLAMOS_TEST_GDB"]
fn gdb_given_no_file_shows_the_parameters_and_locals_of_a_sasc_program() {
    let gdb = gdb().expect("no m68k-amigaos-gdb on the PATH and no VOLAMOS_TEST_GDB");
    let fixtures = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures");

    // `triple()` is `static`, so no `HUNK_SYMBOL` names it: only the
    // `SRC6` block does, with its parameter `n` in D7 and local `r` on the
    // stack. `main()`'s `i` and `total` are seen from `triple()`'s caller.
    // The globals and the `static calls` are in the data hunk, whose base
    // comes from the exported variables' symbols.
    let (output, program_output, code) = run_session(
        &gdb,
        &format!("{fixtures}/sasc_debug"),
        false,
        &["-V", &format!("WORK:{fixtures}")],
        &[
            "break triple",
            "continue",
            "info args",
            "info locals",
            "bt",
            "up",
            "info locals",
            "print/x initialized",
            "print origin",
            "print &uninitialized",
            "print &calls",
            "delete",
            // A block with a variable of its own, in a function with a local
            // structure and typedef: the block's `inner` is a local while
            // the line is in it.
            "break sasc_debug.c:42",
            "continue",
            "info locals",
            "delete",
            // A structure with an array, a typedef, a union, bit-fields, an
            // enumeration, a function pointer and pointers, seen from
            // `look()`, after its prologue has moved the argument.
            "break look",
            "continue",
            "next",
            "print r->arr",
            "print/x r->un",
            "print r->bf",
            "print r->col",
            "print r->fn",
            "print *r->words@2",
            "print fixed",
            "delete",
            "continue",
        ],
    );

    let expected = [
        "Breakpoint 1 at 0x",
        "Breakpoint 1, triple (n=0) at ",
        "sasc_debug.c:",
        "n = 0",
        "r = 0",
        // `seen`, a `static` in `triple()`, is one of its locals as gdb sees it.
        "seen = 0",
        "#0  triple (n=0) at ",
        "#1  0x",
        " in main () at ",
        "i = 0",
        "total = 0",
        // Data, a structure, BSS and a `static` in BSS, at the program's
        // own addresses.
        "= 0x2a",
        "{x = 1, y = 2}",
        "(int *) 0x",
        "(int *) 0x",
        "Breakpoint 2, scoped (a=5)",
        "inner = 6",
        "t = 5",
        "s = {p = 5, q = 6}",
        "Breakpoint 3, look",
        "= {4, 5, 6, 7}",
        "i = 0x1020304",
        "{a = 5, b = 17, c = -3}",
        "= GREEN",
        "<bump>",
        "\"ab\"",
        "{a = 5, b = 17, c = -3}",
        "exited normally",
    ];
    let mut rest = output.as_str();
    for text in expected {
        let Some(at) = rest.find(text) else {
            panic!("{text:?} missing, or out of order, in gdb's output:\n{output}");
        };
        rest = &rest[at + text.len()..];
    }
    assert_eq!(program_output, "total=9\n");
    assert_eq!(code, Some(0));
}

#[test]
#[ignore = "needs m68k-amigaos-gdb: on the PATH, or named by VOLAMOS_TEST_GDB"]
fn gdb_given_no_file_finds_the_lines_of_every_code_hunk() {
    let gdb = gdb().expect("no m68k-amigaos-gdb on the PATH and no VOLAMOS_TEST_GDB");
    let fixtures = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures");

    // `fixtures/multihunk` has two code hunks: `main` calls `helper`, which is
    // in the second. gdb moves the first by `qOffsets` and is told to load the
    // second, as a library, where it is.
    let (output, _, code) = run_session(
        &gdb,
        &format!("{fixtures}/multihunk"),
        false,
        &["-V", &format!("WORK:{fixtures}")],
        &[
            "info sharedlibrary",
            "break main",
            "break helper",
            "info line main",
            "info line helper",
            "continue",
            "continue",
        ],
    );

    let expected = [
        "hunk1.elf",
        "Breakpoint 1 at 0x",
        "multihunk.s, line 12",
        "Breakpoint 2 at 0x",
        "multihunk.s, line 28",
        "Line 12 of ",
        "<main>",
        "Line 28 of ",
        "<helper>",
        "Breakpoint 2, helper () at ",
        "multihunk.s:28",
        "exited normally",
    ];
    let mut rest = output.as_str();
    for text in expected {
        let Some(at) = rest.find(text) else {
            panic!("{text:?} missing, or out of order, in gdb's output:\n{output}");
        };
        rest = &rest[at + text.len()..];
    }
    assert_eq!(code, Some(0));
}

#[test]
#[ignore = "needs m68k-amigaos-gdb: on the PATH, or named by VOLAMOS_TEST_GDB"]
fn gdb_reads_the_statics_of_a_module_that_exports_nothing_from_a_link_map() {
    let gdb = gdb().expect("no m68k-amigaos-gdb on the PATH and no VOLAMOS_TEST_GDB");
    let fixtures = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures");
    let commands = [
        // In `bump2()` of `sasc_statics2.c` (at its `return`, after `z2++`), whose `static`s z2 and d2 no
        // symbol names (it exports nothing), and `main()`'s module's z1 and
        // d1: its `static` data `d1` has no exported data variable beside it.
        "break sasc_statics2.c:8",
        "continue",
        "print z2",
        "print d2",
        "print 'sasc_statics.c'::z1",
        "print 'sasc_statics.c'::d1",
        "delete",
        "continue",
    ];
    // `sasc_statics.map`, written by `slink ... MAP sasc_statics.map H`, is
    // beside the executable: the statics are where the map puts them.
    let (output, _, code) = run_session(
        &gdb,
        &format!("{fixtures}/sasc_statics"),
        false,
        &["-V", &format!("WORK:{fixtures}")],
        &commands,
    );
    for text in ["= 1\n", "= 7\n", "= 3\n", "= 3\n", "exited normally"] {
        assert!(output.contains(text), "{text:?} missing in:\n{output}");
    }
    assert_eq!(code, Some(0));

    // The same program with no map beside it: gdb has no `z2` to read.
    let alone = std::env::temp_dir().join(format!("volamos-statics-{}", std::process::id()));
    std::fs::create_dir_all(&alone).unwrap();
    let copy = alone.join("sasc_statics");
    std::fs::copy(format!("{fixtures}/sasc_statics"), &copy).unwrap();
    let (output, _, _) = run_session(
        &gdb,
        copy.to_str().unwrap(),
        false,
        &["-V", &format!("WORK:{fixtures}")],
        &commands,
    );
    std::fs::remove_dir_all(&alone).unwrap();
    assert!(
        output.contains("No symbol \"z2\" in current context"),
        "{output}"
    );
}

#[test]
#[ignore = "needs m68k-amigaos-gdb: on the PATH, or named by VOLAMOS_TEST_GDB"]
fn gdb_reads_structures_and_unions_with_no_tag_inside_others() {
    let gdb = gdb().expect("no m68k-amigaos-gdb on the PATH and no VOLAMOS_TEST_GDB");
    let fixtures = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures");
    // At `printf()` of `sasc_anon.c`: `lo` has an anonymous union and an
    // anonymous structure and enumeration among its members, `lu` a union
    // with an anonymous structure, and `last` comes after them all in the
    // function's own records. The globals are in BSS.
    let (output, program_output, code) = run_session(
        &gdb,
        &format!("{fixtures}/sasc_anon"),
        false,
        &["-V", &format!("WORK:{fixtures}")],
        &[
            "break sasc_anon.c:39",
            "continue",
            "info locals",
            "print lo.v",
            "print lo.v.w.hi",
            "print lo.pt",
            "print lo.state",
            "print lu.s",
            "print lu.in",
            "print gu",
            "print sizeof(go)",
            "ptype go.v",
            "delete",
            "continue",
        ],
    );
    let expected = [
        "Breakpoint 1, main () at ",
        "lu = {s = {a = 65538, b = 3}, whole = 65538, in = {c1 = 0 '\\000', s1 = 1}}",
        "lo = {tag = 1, v = {w = {lo = 3, hi = 4}, l = 196612}, pt = {x = 5, y = 6}, state = ON, tail = 9}",
        "last = 5",
        "= {w = {lo = 3, hi = 4}, l = 196612}",
        "= 4",
        "= {x = 5, y = 6}",
        "= ON",
        "= {a = 65538, b = 3}",
        "= {c1 = 0 '\\000', s1 = 1}",
        "= {s = {a = 7, b = 0}, whole = 7, in = {c1 = 0 '\\000', s1 = 0}}",
        "= 24",
        "type = union {",
        "exited normally",
    ];
    let mut rest = output.as_str();
    for text in expected {
        let Some(at) = rest.find(text) else {
            panic!("{text:?} missing, or out of order, in gdb's output:\n{output}");
        };
        rest = &rest[at + text.len()..];
    }
    assert_eq!(program_output, "65538 5\n");
    assert_eq!(code, Some(0));
}

#[test]
#[ignore = "needs m68k-amigaos-gdb: on the PATH, or named by VOLAMOS_TEST_GDB"]
fn gdb_reads_pointers_to_structures_declared_and_not_defined() {
    let gdb = gdb().expect("no m68k-amigaos-gdb on the PATH and no VOLAMOS_TEST_GDB");
    let fixtures = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures");
    // At `return` in `use()`: its parameter and local are pointers to a
    // structure and a union that are only declared, and `after` comes after
    // them. `struct late`, declared first and defined later, is one structure.
    let (output, program_output, code) = run_session(
        &gdb,
        &format!("{fixtures}/sasc_incomplete"),
        false,
        &["-V", &format!("WORK:{fixtures}")],
        &[
            "break sasc_incomplete.c:27",
            "continue",
            "info args",
            "info locals",
            "print gh",
            "print *gh.o",
            "print *gh.l",
            "print gp",
            "ptype gh.u",
            "delete",
            "continue",
        ],
    );
    let expected = [
        "Breakpoint 1, use (p=0x0)",
        "p = 0x0",
        "q = 0x0",
        "after = 2",
        "= {o = 0x0, u = 0x0, e = 0x0, l = 0x",
        "= <incomplete type>",
        "= {a = 4, next = 0x0}",
        "(struct opaque *) 0x0",
        "type = union uopaque {",
        "<incomplete type>",
        "exited normally",
    ];
    let mut rest = output.as_str();
    for text in expected {
        let Some(at) = rest.find(text) else {
            panic!("{text:?} missing, or out of order, in gdb's output:\n{output}");
        };
        rest = &rest[at + text.len()..];
    }
    assert!(!output.contains("enum opaque"), "{output}");
    assert_eq!(program_output, "2\n");
    assert_eq!(code, Some(0));
}
