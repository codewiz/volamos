//! With no `--cwd`, the guest starts in the host's current directory (issue #518): a relative name
//! a program is given means what it does in a shell. The program opens `example.txt` and exits 7 if
//! it is there, 0 if not.

use std::path::Path;
use std::process::{Command, Output};

fn program() -> Vec<u8> {
    let mut code: Vec<u16> = vec![
        0x41FA, 0x001A, // lea name(pc),a0
        0x2208, // move.l a0,d1
        0x243C, 0x0000, 0x03ED, // move.l #MODE_OLDFILE,d2
        0x4EAE, 0xFFE2, // jsr -30(a6): Open
        0x4A80, // tst.l d0
        0x6704, // beq.s +4
        0x7007, // moveq #7,d0
        0x4E75, // rts
        0x7000, // moveq #0,d0
        0x4E75, // rts
    ];
    // "example.txt\0"
    code.extend([0x6578, 0x616D, 0x706C, 0x652E, 0x7478, 0x7400]);
    let mut out = Vec::new();
    let mut push = |w: u32| out.extend_from_slice(&w.to_be_bytes());
    for w in [
        0x3F3,
        0,
        1,
        0,
        0,
        (code.len() / 2) as u32,
        0x3E9,
        (code.len() / 2) as u32,
    ] {
        push(w);
    }
    for pair in code.chunks(2) {
        push((u32::from(pair[0]) << 16) | u32::from(pair[1]));
    }
    push(0x3F2);
    out
}

struct Dirs {
    base: std::path::PathBuf,
    project: std::path::PathBuf,
    other: std::path::PathBuf,
    prog: std::path::PathBuf,
}

fn dirs(tag: &str) -> Dirs {
    let base = std::env::temp_dir().join(format!("volamos-defcwd-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let project = base.join("project");
    let other = base.join("other");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(project.join("example.txt"), b"hi").unwrap();
    let prog = base.join("prog");
    std::fs::write(&prog, program()).unwrap();
    Dirs {
        base,
        project,
        other,
        prog,
    }
}

fn run(cwd: &Path, prog: &Path, flags: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_volamos"))
        .current_dir(cwd)
        .args(flags)
        .arg(prog)
        .output()
        .expect("failed to run volamos")
}

fn code(output: &Output) -> Option<i32> {
    output.status.code()
}

#[test]
fn the_guest_starts_in_the_host_current_directory() {
    let d = dirs("plain");
    let output = run(&d.project, &d.prog, &[]);
    assert_eq!(code(&output), Some(7), "{output:?}");
    let _ = std::fs::remove_dir_all(&d.base);
}

#[test]
fn a_command_line_volume_no_longer_claims_the_current_directory() {
    let d = dirs("volume");
    let other = format!("OTHER:{}", d.other.display());
    // Where the user is, not the first -V volume (which has no example.txt).
    let output = run(&d.project, &d.prog, &["-V", &other]);
    assert_eq!(code(&output), Some(7), "{output:?}");
    // A volume that covers the current directory is used, not a second one.
    let work = format!("PROJ:{}", d.project.display());
    let output = run(&d.project, &d.prog, &["-V", &other, "-V", &work]);
    assert_eq!(code(&output), Some(7), "{output:?}");
    let _ = std::fs::remove_dir_all(&d.base);
}

#[test]
fn an_explicit_cwd_and_no_defaults_keep_the_old_rule() {
    let d = dirs("old");
    let other = format!("OTHER:{}", d.other.display());
    let output = run(&d.project, &d.prog, &["-V", &other, "--cwd", "OTHER:"]);
    assert_eq!(code(&output), Some(0), "an explicit --cwd wins: {output:?}");
    let output = run(&d.project, &d.prog, &["--no-defaults", "-V", &other]);
    assert_eq!(code(&output), Some(0), "--no-defaults: {output:?}");
    let _ = std::fs::remove_dir_all(&d.base);
}

#[test]
fn a_users_own_work_volume_keeps_the_old_default() {
    let d = dirs("work");
    let work = format!("WORK:{}", d.other.display());
    let output = run(&d.project, &d.prog, &["-V", &work]);
    assert_eq!(code(&output), Some(0), "WORK: is the user's: {output:?}");
    let _ = std::fs::remove_dir_all(&d.base);
}

#[test]
fn a_config_file_can_turn_it_off_and_a_subdirectory_of_a_volume_is_used_as_it_is() {
    let d = dirs("config");
    // DEFAULTS=false in the project's own .volamos: the old rule, so the first -V volume.
    std::fs::write(d.project.join(".volamos"), "DEFAULTS=false\n").unwrap();
    let other = format!("OTHER:{}", d.other.display());
    let output = run(&d.project, &d.prog, &["-V", &other]);
    assert_eq!(code(&output), Some(0), "{output:?}");
    std::fs::remove_file(d.project.join(".volamos")).unwrap();

    // The current directory is a subdirectory of a volume: the guest starts there, in that volume.
    let sub = d.project.join("sub");
    std::fs::create_dir(&sub).unwrap();
    std::fs::write(sub.join("example.txt"), b"hi").unwrap();
    let whole = format!("PROJ:{}", d.base.display());
    let output = run(&sub, &d.prog, &["-V", &other, "-V", &whole]);
    assert_eq!(code(&output), Some(7), "{output:?}");
    let _ = std::fs::remove_dir_all(&d.base);
}

#[test]
fn a_users_work_assign_keeps_the_old_default_too() {
    let d = dirs("assign");
    let other = format!("OTHER:{}", d.other.display());
    let output = run(&d.project, &d.prog, &["-V", &other, "-a", "WORK:OTHER:"]);
    assert_eq!(code(&output), Some(0), "{output:?}");
    let _ = std::fs::remove_dir_all(&d.base);
}
