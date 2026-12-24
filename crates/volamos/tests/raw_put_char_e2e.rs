//! End-to-end test of exec's `RawPutChar` against the real `volamos`
//! binary, with a tiny hunk executable assembled by hand in the test.

use std::fs;
use std::process::Command;

/// ```text
/// movea.l 4.w,a6
/// move.l  #char,d0        ; for each of `chars`
/// jsr     -516(a6)        ; RawPutChar
/// moveq   #0,d0
/// rts
/// ```
fn program_bytes(chars: &[u32]) -> Vec<u8> {
    let mut words: Vec<u16> = vec![0x2C78, 0x0004];
    for c in chars {
        words.extend([0x203C, (c >> 16) as u16, *c as u16, 0x4EAE, 0xFDFC]);
    }
    words.extend([0x7000, 0x4E75]);
    if !words.len().is_multiple_of(2) {
        words.push(0x4E71); // a hunk is a whole number of longwords
    }
    let longs = (words.len() / 2) as u32;

    // HUNK_HEADER for one hunk, and HUNK_CODE
    let mut out: Vec<u8> = [0x3F3, 0, 1, 0, 0, longs, 0x3E9, longs]
        .iter()
        .flat_map(|long: &u32| long.to_be_bytes())
        .collect();
    out.extend(words.iter().flat_map(|word| word.to_be_bytes()));
    out.extend(0x3F2u32.to_be_bytes()); // HUNK_END
    out
}

#[test]
fn prints_to_stderr_and_skips_nul() {
    let path = std::env::temp_dir().join(format!("volamos-rawputchar-{}", std::process::id()));
    // Only the low byte of D0 counts: $100 is a NUL too.
    let chars = [u32::from(b'H'), 0, u32::from(b'i'), 0x100, u32::from(b'\n')];
    fs::write(&path, program_bytes(&chars)).unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_volamos"))
        .arg(&path)
        .output()
        .expect("failed to run the volamos binary");
    let _ = fs::remove_file(&path);

    assert_eq!(out.status.code(), Some(0));
    assert_eq!(out.stderr, b"Hi\n");
    assert!(out.stdout.is_empty());
}
