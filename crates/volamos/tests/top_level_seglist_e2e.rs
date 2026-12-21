//! The program volamos runs is loaded as `LoadSeg` loads one (issue #680): each hunk a block with
//! the size and next-segment longwords before it, which a program may rely on. A flat load, with
//! the hunks packed back to back and an exit stub where the first `next_seg` belongs, sent an
//! executable packer's stub (the AROS nightly's C: commands) to a wild address.

use std::process::Command;

fn hunk_executable(code_words: &[u16], data_longs: &[u32]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut push = |words: &[u32]| {
        for w in words {
            out.extend_from_slice(&w.to_be_bytes());
        }
    };
    assert_eq!(code_words.len() % 2, 0);
    // HUNK_HEADER: no names, 2 hunks (first 0, last 1), their sizes in longwords.
    push(&[
        0x3F3,
        0,
        2,
        0,
        1,
        (code_words.len() / 2) as u32,
        data_longs.len() as u32,
    ]);
    push(&[0x3E9, (code_words.len() / 2) as u32]);
    for pair in code_words.chunks(2) {
        push(&[(u32::from(pair[0]) << 16) | u32::from(pair[1])]);
    }
    push(&[0x3F2, 0x3EA, data_longs.len() as u32]);
    push(data_longs);
    push(&[0x3F2]);
    out
}

fn run(name: &str, program: &[u8]) -> (Option<i32>, String) {
    let dir =
        std::env::temp_dir().join(format!("volamos-seglist-e2e-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("prog");
    std::fs::write(&path, program).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_volamos"))
        .arg(&path)
        .output()
        .expect("failed to run volamos");
    let _ = std::fs::remove_dir_all(&dir);
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// The first hunk follows its `next_seg` to the second, whose own `next_seg` is 0: exit code 7.
#[test]
fn a_program_can_walk_its_own_seglist() {
    let code = [
        0x41FA, 0xFFFA, // lea -6(pc),a0: the next_seg longword before the code
        0x2010, // move.l (a0),d0
        0xE588, // lsl.l #2,d0
        0x2040, // movea.l d0,a0: the second segment's next_seg
        0x4A90, // tst.l (a0)
        0x6604, // bne.s +4
        0x7007, // moveq #7,d0
        0x4E75, // rts
        0x7000, // moveq #0,d0
        0x4E75, // rts
        0x4E71, // nop (pad to a longword)
    ];
    let (status, stderr) = run("walk", &hunk_executable(&code, &[0xDEAD_BEEF]));
    assert_eq!(status, Some(7), "{stderr}");
}

fn free_last_segment_program() -> Vec<u8> {
    let code = [
        0x2C78, 0x0004, // movea.l 4.w,a6
        0x41FA, 0xFFF6, // lea -10(pc),a0: the first next_seg
        0x2010, // move.l (a0),d0
        0xE588, // lsl.l #2,d0
        0x2040, // movea.l d0,a0: the last segment's next_seg
        0x2028, 0xFFFC, // move.l -4(a0),d0: its seg_length
        0x43E8, 0xFFFC, // lea -4(a0),a1: the block
        0x4EAE, 0xFF2E, // jsr -210(a6): FreeMem
        0x7007, // moveq #7,d0
        0x4E75, // rts
        0x4E71, // nop (pad to a longword)
    ];
    hunk_executable(&code, &[0xDEAD_BEEF, 0, 0])
}

/// A packer's stub frees its own last segment with the size it finds in front of it.
#[test]
fn a_program_can_free_a_segment_with_its_seg_length() {
    let (status, stderr) = run("free", &free_last_segment_program());
    assert_eq!(status, Some(7), "{stderr}");
}

/// The same under `--sanitize`, where the segments are heap blocks with redzones and a freed one is
/// quarantined: freeing its own running segment is not a violation of the program.
#[test]
fn a_program_can_free_a_segment_with_its_seg_length_under_sanitize() {
    let dir = std::env::temp_dir().join(format!("volamos-seglist-e2e-{}-san", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("prog");
    std::fs::write(&path, free_last_segment_program()).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_volamos"))
        .arg("--sanitize")
        .arg(&path)
        .output()
        .expect("failed to run volamos");
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(
        output.status.code(),
        Some(7),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
