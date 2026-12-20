//! `extras/cpuprobe` runs to the end under every `--cpu` and reports what that CPU does (issue
//! #668). This guards the probe itself -- the trap catcher, the frame decoding, the output
//! format -- and a few rows whose answer is certain on any 680x0; it does not say volamos models
//! a CPU right, which is what comparing a real machine's result file is for.

use std::process::Command;

fn probe(cpu: &str, fpu: Option<&str>) -> Vec<String> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_volamos"));
    command.args(["--cpu", cpu]);
    if let Some(fpu) = fpu {
        command.args(["--fpu", fpu]);
    }
    let output = command
        .arg(format!(
            "{}/../../extras/cpuprobe/cpuprobe",
            env!("CARGO_MANIFEST_DIR")
        ))
        .output()
        .expect("failed to run volamos");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        output.status.success(),
        "--cpu {cpu}: {stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!stdout.contains("UNKNOWN-FORMAT"), "--cpu {cpu}: {stdout}");
    stdout.lines().map(str::to_string).collect()
}

/// The result of the test called `name`: the text after the tab.
fn result<'a>(lines: &'a [String], name: &str) -> &'a str {
    lines
        .iter()
        .find_map(|l| l.strip_prefix(name)?.strip_prefix('\t'))
        .unwrap_or_else(|| panic!("no test {name:?} in {lines:#?}"))
}

#[test]
fn every_cpu_runs_every_test_and_the_rows_that_hold_on_any_680x0_do() {
    for cpu in ["68000", "68010", "68020", "68030", "68040", "68060"] {
        let lines = probe(cpu, None);
        assert_eq!(lines[0], "cpuprobe 1", "--cpu {cpu}");
        let tests = lines.iter().filter(|l| l.contains('\t')).count();
        assert_eq!(tests, 60, "--cpu {cpu}: {lines:#?}");
        // Exceptions every CPU takes, with their vector numbers.
        assert!(result(&lines, "illegal").starts_with("trap vector=4 "));
        assert!(result(&lines, "divu.w d1,d0 (d1=0)").starts_with("trap vector=5 "));
        assert!(result(&lines, "chk.w d0,d1 (d1=-1)").starts_with("trap vector=6 "));
        assert!(result(&lines, "trapv (v set)").starts_with("trap vector=7 "));
        assert!(result(&lines, "trap #0").starts_with("trap vector=32 "));
    }
}

#[test]
fn the_instruction_set_grows_with_the_cpu_as_it_did_on_the_chips() {
    let c68000 = probe("68000", None);
    let c68010 = probe("68010", None);
    let c68020 = probe("68020", None);
    // MOVE from CCR arrived with the 68010, EXTB.L and the bit-field instructions with the 68020.
    assert!(result(&c68000, "move.w ccr,d0").starts_with("trap vector=4 "));
    assert!(result(&c68010, "move.w ccr,d0").starts_with("ok "));
    assert!(result(&c68010, "extb.l d0").starts_with("trap vector=4 "));
    assert!(result(&c68020, "extb.l d0").starts_with("ok d0=ffffff80"));
    assert!(result(&c68020, "bfextu d0{0:32},d1").starts_with("ok d0=ffffffff d1=ffffffff"));
    // A 68000 stacks a longer frame for an address error and a 68010 a format-8 one; a 68020 and
    // later do not fault on a misaligned data access at all.
    assert!(result(&c68000, "move.w (a1),d0 (odd)").starts_with("trap vector=3 status="));
    assert!(result(&c68010, "move.w (a1),d0 (odd)").contains("format=8"));
    assert!(result(&c68020, "move.w (a1),d0 (odd)").starts_with("ok "));
}

#[test]
fn the_68060_leaves_movep_to_its_support_package() {
    let lines = probe("68060", None);
    assert!(result(&lines, "movep.w d0,0(a0)").starts_with("trap vector=61 "));
    assert!(
        probe("68030", None)
            .iter()
            .any(|l| l.starts_with("movep.w d0,0(a0)\tok "))
    );
}

#[test]
fn the_fpu_tests_give_the_results_every_fpu_gives_and_a_missing_fpu_traps_in_line_f() {
    // 1 + 2 = 3 and 1 / 0 = infinity with the divide-by-zero flag, in extended precision.
    let with_fpu = probe("68040", None);
    assert!(result(&with_fpu, "fadd.x 1+2").contains(" x=40000000.c0000000.00000000"));
    let div = result(&with_fpu, "fdiv.x 1/0");
    assert!(div.contains(" x=7fff0000.00000000.00000000"), "{div}");
    let fpsr = u32::from_str_radix(&div["ok fpsr=".len().."ok fpsr=".len() + 8], 16).unwrap();
    assert_ne!(fpsr & 0x0000_0400, 0, "DZ status bit: {div}");
    // No FPU: every FPU test is a Line-F trap on the instruction itself.
    let without = probe("68020", None);
    assert!(result(&without, "fadd.x 1+2").starts_with("trap vector=11 "));
    // The 68020 and later take TRAPcc and CHK2; a 68000 finds them illegal.
    assert!(result(&without, "trapf").starts_with("ok "));
    assert!(result(&without, "chk2.l (a0),d0 (0 < 1)").starts_with("trap vector=6 "));
    assert!(result(&probe("68000", None), "trapf").starts_with("trap vector=4 "));
}
