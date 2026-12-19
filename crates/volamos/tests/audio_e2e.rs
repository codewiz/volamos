//! The built-in `volamos.audio` AHI driver (issue #629), with `fixtures/ahihost`: the host
//! side of a driver, as `ahi.device` and ARI's server are. It reads the mode file
//! `DEVS:AudioModes/VOLAMOS` that `--audio-wav` makes appear, opens
//! `DEVS:AHI/volamos.audio`, allocates and starts it, and its hooks write a known pattern
//! (the third pass skipped by the pre-timer) that must come out in the WAV file.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn fixture() -> String {
    format!("{}/../../fixtures/ahihost", env!("CARGO_MANIFEST_DIR"))
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("volamos-audio-e2e-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn run(args: &[&str], wav: Option<&Path>) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_volamos"));
    command.args(["--cpu", "68020", "--clock-mhz", "25"]);
    if let Some(wav) = wav {
        command.arg("--audio-wav").arg(wav);
    }
    command
        .args(args)
        .arg(fixture())
        .output()
        .expect("failed to run volamos")
}

const EXPECTED_STDOUT: &str = "\
DEVS:AudioModes has VOLAMOS
mode file driver: volamos
mode file mode id: 0x00490001, name: volamos:16 bit stereo++
driver version 4
bits 16, 7 rates, index of 40000 Hz is 5 (44100 Hz)
author volamos, version volamos.audio 1.0\r
AllocAudio: error=0 mixing=1 timing=1 stereo=1, rate 44100
second AllocAudio refused: 1
441 frames a pass
Start: 0
passes: player ok, pre-timer ok, mixer ok, post-timer ok
third pass skipped: yes
frames mixed: 21609
passes 50
AllocAudio after FreeAudio: error=0, asked 22050 Hz, got 44100
";

/// The samples the fixture's mixer writes: left `i * 97 % 20001 - 10000`, right the
/// negative, counted over the frames mixed; the third pass is not mixed and is silence.
fn expected_samples(passes: usize) -> Vec<i16> {
    let mut out = Vec::new();
    let mut counter: u32 = 0;
    for pass in 0..passes {
        for _ in 0..441 {
            if pass == 2 {
                out.extend([0, 0]);
            } else {
                let l = (counter.wrapping_mul(97) % 20001) as i32 - 10000;
                out.extend([l as i16, (-l) as i16]);
                counter += 1;
            }
        }
    }
    out
}

fn read_wav(path: &Path) -> (u32, Vec<i16>) {
    let bytes = std::fs::read(path).expect("the WAV file");
    assert_eq!(&bytes[0..4], b"RIFF");
    assert_eq!(&bytes[8..16], b"WAVEfmt ");
    assert_eq!(
        u16::from_le_bytes(bytes[22..24].try_into().unwrap()),
        2,
        "stereo"
    );
    assert_eq!(
        u16::from_le_bytes(bytes[34..36].try_into().unwrap()),
        16,
        "16-bit"
    );
    let rate = u32::from_le_bytes(bytes[24..28].try_into().unwrap());
    let data_len = u32::from_le_bytes(bytes[40..44].try_into().unwrap()) as usize;
    assert_eq!(data_len, bytes.len() - 44, "the data chunk's size is final");
    assert_eq!(
        u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize,
        bytes.len() - 8,
        "the RIFF size is final"
    );
    let samples = bytes[44..]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| i16::from_le_bytes(*b))
        .collect();
    (rate, samples)
}

#[test]
fn a_host_plays_through_the_built_in_driver_into_a_wav_file() {
    let tmp = TempDir::new("play");
    let wav = tmp.0.join("out.wav");
    let output = run(&[], Some(&wav));
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(stdout, EXPECTED_STDOUT, "stderr: {stderr}");
    assert!(output.status.success(), "stderr: {stderr}");
    assert!(
        stderr.contains("audio: 50 passes, 22050 frames at 44100 Hz (0.500 s)")
            && stderr.contains("1 skipped, 0 late"),
        "stderr: {stderr}"
    );
    let (rate, samples) = read_wav(&wav);
    assert_eq!(rate, 44100);
    assert_eq!(samples.len(), 50 * 441 * 2);
    assert_eq!(samples, expected_samples(50), "the pattern the mixer wrote");
}

/// A 16-bit mono mixing buffer (`AHIST_M16S`, what stock `ahi.device` 4.18 asks for)
/// plays on both channels.
#[test]
fn a_mono_mix_plays_on_both_channels() {
    let tmp = TempDir::new("mono");
    let wav = tmp.0.join("out.wav");
    let output = Command::new(env!("CARGO_BIN_EXE_volamos"))
        .args(["--cpu", "68020", "--clock-mhz", "25", "--audio-wav"])
        .arg(&wav)
        .arg(fixture())
        .arg("mono")
        .output()
        .expect("failed to run volamos");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "stderr: {stderr}");
    assert!(!stderr.contains("not 16-bit"), "stderr: {stderr}");
    let (_, samples) = read_wav(&wav);
    let expected: Vec<i16> = expected_samples(50)
        .chunks(2)
        .flat_map(|frame| [frame[0], frame[0]])
        .collect();
    assert_eq!(samples, expected, "the left sample, on both channels");
}

#[test]
fn the_same_run_gives_the_same_wav_file() {
    let tmp = TempDir::new("repeat");
    let (first, second) = (tmp.0.join("a.wav"), tmp.0.join("b.wav"));
    assert!(run(&[], Some(&first)).status.success());
    assert!(run(&[], Some(&second)).status.success());
    assert_eq!(
        std::fs::read(&first).unwrap(),
        std::fs::read(&second).unwrap(),
        "paced by emulated time, a capture does not depend on the host"
    );
}

#[test]
fn without_audio_there_is_no_driver_and_no_mode_file() {
    let output = run(&[], None);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(stdout, "no DEVS:AudioModes\n");
    assert_eq!(output.status.code(), Some(20));
}

#[test]
fn the_report_json_has_an_audio_section() {
    let tmp = TempDir::new("report");
    let (wav, report) = (tmp.0.join("out.wav"), tmp.0.join("report.json"));
    let output = run(&["--report-json", report.to_str().unwrap()], Some(&wav));
    assert!(output.status.success());
    let json = std::fs::read_to_string(&report).unwrap();
    for needle in [
        "\"audio\": {",
        "\"sink\": \"wav\"",
        "\"rate\": 44100",
        "\"passes\": 50",
        "\"frames\": 22050",
        "\"skipped_passes\": 1",
        "\"late_passes\": 0",
    ] {
        assert!(json.contains(needle), "{needle} not in {json}");
    }
}

/// `--audio-stems DIR` makes `master.wav` and a `source-1.wav` for the one start of the
/// driver, the same samples as the `--audio-wav` file of the same run.
#[test]
fn audio_stems_writes_a_master_and_a_source() {
    let dir = TempDir::new("stems");
    let wav = dir.0.join("out.wav");
    let stems = dir.0.join("stems");
    let output = Command::new(env!("CARGO_BIN_EXE_volamos"))
        .args(["--cpu", "68020", "--clock-mhz", "25", "--audio-wav"])
        .arg(&wav)
        .arg("--audio-stems")
        .arg(&stems)
        .arg(fixture())
        .output()
        .expect("failed to run volamos");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let expected = std::fs::read(&wav).unwrap();
    assert!(expected.len() > 44);
    assert_eq!(std::fs::read(stems.join("master.wav")).unwrap(), expected);
    assert_eq!(std::fs::read(stems.join("source-1.wav")).unwrap(), expected);
    assert!(!stems.join("source-2.wav").exists());
}
