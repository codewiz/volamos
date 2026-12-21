//! `--no-sidecars` keeps `.uaem` metadata sidecars from being written, and ignores the ones that
//! are there (issue #684). The program calls `SetProtection("W:f.txt", 2)` and exits with 7.

use std::path::Path;
use std::process::{Command, Output};

fn program() -> Vec<u8> {
    let mut code: Vec<u16> = vec![
        0x41FA, 0x000E, // lea name(pc),a0
        0x2208, // move.l a0,d1
        0x7402, // moveq #2,d2
        0x4EAE, 0xFF46, // jsr -186(a6): SetProtection
        0x7007, // moveq #7,d0
        0x4E75, // rts
    ];
    // "W:f.txt\0"
    code.extend([0x573A, 0x662E, 0x7478, 0x7400]);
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

fn run(dir: &Path, flags: &[&str]) -> Output {
    let prog = dir.join("prog");
    std::fs::write(&prog, program()).unwrap();
    std::fs::write(dir.join("f.txt"), b"hi").unwrap();
    Command::new(env!("CARGO_BIN_EXE_volamos"))
        .arg("-V")
        .arg(format!("W:{}", dir.display()))
        .args(flags)
        .arg(&prog)
        .output()
        .expect("failed to run volamos")
}

fn temp(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("volamos-nosidecars-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn a_sidecar_is_written_unless_the_volume_is_named() {
    let dir = temp("default");
    let output = run(&dir, &[]);
    assert_eq!(output.status.code(), Some(7), "{output:?}");
    assert!(
        dir.join("f.txt.uaem").exists(),
        "the default keeps a sidecar"
    );
    let _ = std::fs::remove_dir_all(&dir);

    for flags in [
        &["--no-sidecars", "W"][..],
        &["--no-sidecars", "*"][..],
        &["--no-sidecars", "w:"][..],
    ] {
        let dir = temp("off");
        let output = run(&dir, flags);
        assert_eq!(output.status.code(), Some(7), "{flags:?}: {output:?}");
        assert!(
            !dir.join("f.txt.uaem").exists(),
            "{flags:?}: no sidecar written"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn naming_another_volume_leaves_this_one_alone() {
    let dir = temp("other");
    let output = run(&dir, &["--no-sidecars", "SYS"]);
    assert_eq!(output.status.code(), Some(7), "{output:?}");
    assert!(dir.join("f.txt.uaem").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_bad_name_is_refused() {
    let dir = temp("bad");
    let output = run(&dir, &["--no-sidecars", "a/b"]);
    assert_ne!(output.status.code(), Some(7));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("--no-sidecars"),
        "{output:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_config_file_key_does_the_same() {
    let dir = temp("config");
    std::fs::write(dir.join(".volamos"), "NO_SIDECARS=W\n").unwrap();
    let prog = dir.join("prog");
    std::fs::write(&prog, program()).unwrap();
    std::fs::write(dir.join("f.txt"), b"hi").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_volamos"))
        .current_dir(&dir)
        .arg("-V")
        .arg(format!("W:{}", dir.display()))
        .arg(&prog)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(7), "{output:?}");
    assert!(!dir.join("f.txt.uaem").exists());
    let _ = std::fs::remove_dir_all(&dir);
}
