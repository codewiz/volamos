//! `volamos.audio`: an AHI audio driver that forwards the mix to the host
//! (issue #629).
//!
//! AHI plays sound through a *driver*, a library `DEVS:AHI/<name>.audio` that
//! `ahi.device` (or ARI's server, which hosts drivers itself) opens with
//! `OpenLibrary()`, asks which modes and rates it has, and then runs: it calls
//! `AHIsub_AllocAudio`, `AHIsub_Start` and `AHIsub_Stop`, and in between the
//! driver, as a task of its own, repeatedly calls AHI's mixing hook to fill a
//! buffer and plays what it gets. This is such a driver, built into the
//! runtime, whose "hardware" is an [`AudioSink`]: a WAV file now, the host's
//! audio device later. It works with the AHI the user supplies and with ARI
//! without either being changed.
//!
//! # What it is
//!
//! A library at [`crate::dispatch::AHISUB_LIBRARY_BASE`] with the
//! `AHIsub_*` vectors of `libraries/ahi_sub.h` (version 4, the one AHI 4 and
//! ARI open it with; [`AHISUB_LVOS`] from the toolchain's
//! `pragmas/ahi_sub_pragmas.h`) as host handlers. It exists only when audio
//! is enabled ([`crate::dispatch::Runtime::enable_audio`]): then
//! `OpenLibrary` of `volamos.audio`, `AHI/volamos.audio` or
//! `DEVS:AHI/volamos.audio` finds it ([`canonical_library_name`]), and the
//! mode file `DEVS:AudioModes/VOLAMOS` ([`mode_file`]) is a virtual file
//! ([`crate::vfs::VirtualFiles`]) naming it, so that AHI and ARI see one
//! mode, 16-bit stereo, [`MODE_ID`].
//!
//! It mixes with AHI's routines (`AHISF_MIXING`), takes 16-bit stereo
//! (`AHIST_S16S`) or mono (`AHIST_M16S`, played on both channels) and says it
//! knows stereo (`AHISF_KNOWSTEREO`) and leaves the timing to the host (`AHISF_TIMING`:
//! the host computes the buffer length from the player frequency). No
//! hi-fi, recording, effects or per-channel mixing in this version.
//!
//! # The pass
//!
//! `AHIsub_Start` makes a process (the *pump*) running a short stub in the
//! reserved region ([`PUMP_STUB`]): wait until the next pass is due
//! (`PumpWait`, which blocks the task like `Delay`), `Forbid()`, do one pass
//! (`PumpMix`), `Permit()`, and again, until `AHIsub_Stop`. A pass is the
//! autodoc's steps 1 to 5, in order, each a call of guest code through the
//! [`crate::dispatch::ContinuationStack`]: the player hook (`A0` hook, `A2`
//! the `AHIAudioCtrlDrv`, `A1` NULL), the pre-timer function (`A2`; if it
//! returns TRUE the pass is silent), the mixer hook (`A1` the buffer), the
//! post-timer function. The buffer is then copied, byte-swapped, to the sink.
//! Offsets into `AHIAudioCtrlDrv` were measured with the toolchain's headers.
//!
//! The next pass is due `ahiac_BuffSamples / ahiac_MixFreq` after the last,
//! on the run's clock ([`crate::runclock`]): wall time normally, emulated time
//! under `--clock-mhz`, which is what makes a capture reproducible. A pass
//! that comes more than a period late is counted ([`AudioStats::late_passes`]);
//! none is skipped, so the sink always gets whole, consecutive buffers.
//!
//! # Limits
//!
//! One allocation at a time (a second `AllocAudio` returns `AHISF_ERROR`).
//! The nested run of a synchronous `System()` has no audio of its own.
//! `AHIsub_Stop` takes effect when the pump next wakes, at most one period
//! later.

use std::fs::File;
use std::io::{self, BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::cpu::{AddressRegister, Cpu, DataRegister};
use crate::dispatch::{AHISUB_LIBRARY_BASE, DispatchError, HandlerContext, LibraryTable};
use crate::lvos::{ArgReg, LvoEntry};
use crate::memory::AddressSpace;

/// The audio mode this driver offers: hardware ID `0x49` in the upper word
/// (not in AHI's or AROS's registries; ARI took `0x48` after checking them),
/// mode 1.
pub const MODE_ID: u32 = 0x0049_0001;

/// The Amiga path of the mode file ([`mode_file`]).
pub const MODE_FILE_PATH: &str = "DEVS:AudioModes/VOLAMOS";

/// The driver's name, which the mode file's `AUDN` chunk gives and AHI turns
/// into `DEVS:AHI/volamos.audio`.
pub const DRIVER_NAME: &str = "volamos";

/// The rates offered, as `AHIDB_Frequency` and `AHIDB_Index` report them.
pub const RATES: [u32; 7] = [8000, 11025, 16000, 22050, 32000, 44100, 48000];

/// Where the pump's stub lives, in the library's chunk of the reserved
/// region ([`crate::dispatch::AHISUB_LIBRARY_BASE`]).
pub const PUMP_STUB: u32 = AHISUB_LIBRARY_BASE + 0x30;

// AHI's constants (`libraries/ahi_sub.h`, `devices/ahi.h`).
const AHISF_ERROR: u32 = 1 << 0;
const AHISF_MIXING: u32 = 1 << 1;
const AHISF_TIMING: u32 = 1 << 2;
const AHISF_KNOWSTEREO: u32 = 1 << 3;
const AHISF_PLAY: u32 = 1 << 0;
const AHIE_OK: u32 = 0;
const AHIE_NOMEM: u32 = 1;
const AHIE_UNKNOWN: u32 = 5;
const AHIS_UNKNOWN: u32 = !0;
/// `ahiac_BuffType`: 16-bit mono, which stock `ahi.device` 4.18 mixes for a
/// one-channel allocation, and 16-bit stereo.
const AHIST_M16S: u32 = 1;
const AHIST_S16S: u32 = 3;
/// Flag bits OR'ed into `ahiac_BuffType` (`AHIST_INPUT`, `AHIST_DYNAMICSAMPLE`):
/// not part of the sample format.
const AHIST_FLAGS: u32 = (1 << 29) | (1 << 31);
const AHIDB_BITS: u32 = 0x8000_006e;
const AHIDB_RECORD: u32 = 0x8000_0072;
const AHIDB_FREQUENCIES: u32 = 0x8000_0073;
const AHIDB_FREQUENCY: u32 = 0x8000_0075;
const AHIDB_AUTHOR: u32 = 0x8000_0076;
const AHIDB_COPYRIGHT: u32 = 0x8000_0077;
const AHIDB_VERSION: u32 = 0x8000_0078;
const AHIDB_ANNOTATION: u32 = 0x8000_0079;
const AHIDB_INDEX: u32 = 0x8000_007c;
const AHIDB_REALTIME: u32 = 0x8000_007d;
const AHIDB_FULLDUPLEX: u32 = 0x8000_0081;
const AHIDB_MIN_MONITOR_VOLUME: u32 = 0x8000_0082;
const AHIDB_MAX_MONITOR_VOLUME: u32 = 0x8000_0083;
const AHIDB_MIN_INPUT_GAIN: u32 = 0x8000_0084;
const AHIDB_MAX_INPUT_GAIN: u32 = 0x8000_0085;
const AHIDB_MIN_OUTPUT_VOLUME: u32 = 0x8000_0086;
const AHIDB_MAX_OUTPUT_VOLUME: u32 = 0x8000_0087;
const AHIDB_INPUTS: u32 = 0x8000_0088;
const AHIDB_OUTPUTS: u32 = 0x8000_008b;
const AHIDB_OUTPUT: u32 = 0x8000_008d;
/// 1.0 as a `Fixed`.
const FIXED_ONE: u32 = 0x1_0000;

// Offsets into `struct AHIAudioCtrlDrv`, measured with the toolchain's
// headers (`offsetof`).
const AC_PLAYER_FUNC: u32 = 12;
const AC_MIX_FREQ: u32 = 28;
const AC_MIXER_FUNC: u32 = 40;
const AC_BUFF_SAMPLES: u32 = 52;
const AC_BUFF_SIZE: u32 = 64;
const AC_BUFF_TYPE: u32 = 68;
const AC_PRE_TIMER: u32 = 72;
const AC_POST_TIMER: u32 = 76;
/// `struct Hook`'s `h_Entry`.
const HOOK_ENTRY: u32 = 8;

/// What a sink counted that the listener would notice: audio the device
/// wanted and the driver had not delivered, and audio the driver delivered
/// that did not fit. A file has neither.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SinkCounters {
    /// Runs of missing frames, played as silence.
    pub underruns: u64,
    /// The frames of silence in them.
    pub underrun_frames: u64,
    /// Times the driver delivered more than the sink had room for.
    pub overruns: u64,
    /// The oldest frames dropped to make room in them.
    pub overrun_frames: u64,
}

/// Where the audio goes: what the driver's "hardware" is.
pub trait AudioSink: Send {
    /// Playback starts at `rate` Hz, 16-bit stereo.
    fn start(&mut self, rate: u32) -> io::Result<()>;
    /// Plays `samples`, interleaved left and right, in host order.
    fn submit(&mut self, samples: &[i16]);
    /// Playback is over for good: flush and close.
    fn finish(&mut self) -> io::Result<()>;
    /// What was counted so far; nothing, for a sink that cannot fall behind.
    fn counters(&self) -> SinkCounters {
        SinkCounters::default()
    }
    /// The driver has stopped (`ended`) or started again (`!ended`): a device
    /// that runs dry after the last buffer has reached the end of the audio,
    /// not fallen behind. A file does not care.
    fn input_ended(&mut self, _ended: bool) {}
    /// A new source of audio begins: the driver was started again after an
    /// allocation (one program's, or one run of it). Only [`StemSink`] tells
    /// them apart.
    fn begin_source(&mut self) {}
}

/// Several sinks at once (`--audio` and `--audio-wav` together): each gets
/// every buffer.
pub struct TeeSink {
    sinks: Vec<Box<dyn AudioSink>>,
    /// What the sinks that failed to start said: they are dropped, the others
    /// carry on, and [`AudioSink::finish`] reports these.
    failed: Vec<String>,
}

impl TeeSink {
    /// A sink that feeds all of `sinks`.
    pub fn new(sinks: Vec<Box<dyn AudioSink>>) -> Self {
        Self {
            sinks,
            failed: Vec::new(),
        }
    }
}

impl AudioSink for TeeSink {
    fn start(&mut self, rate: u32) -> io::Result<()> {
        // A sink that cannot start (no audio device, say) is left out and
        // said so; the others carry on, so a WAV file is still made.
        let mut kept = Vec::new();
        for mut sink in std::mem::take(&mut self.sinks) {
            match sink.start(rate) {
                Ok(()) => kept.push(sink),
                Err(error) => {
                    eprintln!("volamos: audio: {error}");
                    self.failed.push(error.to_string());
                }
            }
        }
        self.sinks = kept;
        if self.sinks.is_empty() {
            return Err(io::Error::other(self.failed.join("; ")));
        }
        Ok(())
    }

    fn submit(&mut self, samples: &[i16]) {
        for sink in &mut self.sinks {
            sink.submit(samples);
        }
    }

    fn finish(&mut self) -> io::Result<()> {
        let mut errors = std::mem::take(&mut self.failed);
        for sink in &mut self.sinks {
            if let Err(error) = sink.finish() {
                errors.push(error.to_string());
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(io::Error::other(errors.join("; ")))
        }
    }

    fn begin_source(&mut self) {
        for sink in &mut self.sinks {
            sink.begin_source();
        }
    }

    fn input_ended(&mut self, ended: bool) {
        for sink in &mut self.sinks {
            sink.input_ended(ended);
        }
    }

    fn counters(&self) -> SinkCounters {
        self.sinks.iter().fold(SinkCounters::default(), |sum, s| {
            let c = s.counters();
            SinkCounters {
                underruns: sum.underruns + c.underruns,
                underrun_frames: sum.underrun_frames + c.underrun_frames,
                overruns: sum.overruns + c.overruns,
                overrun_frames: sum.overrun_frames + c.overrun_frames,
            }
        })
    }
}

/// Discards everything: audio with nowhere to go.
#[derive(Debug, Default)]
pub struct NullSink;

impl AudioSink for NullSink {
    fn start(&mut self, _rate: u32) -> io::Result<()> {
        Ok(())
    }
    fn submit(&mut self, _samples: &[i16]) {}
    fn finish(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// `--audio-stems DIR`: the audio as `master.wav` (everything the driver
/// played) and one `source-N.wav` for each time the driver was started
/// ([`AudioSink::begin_source`]; N from 1), the way Copperline writes
/// stems. Every file is as long as the master and time-aligned with it, a
/// source's file silent wherever the master holds another source's audio, so
/// the sources sum to the master. A source is a start of the driver, not a
/// channel: `ahi.device` mixes a program's channels before the driver sees
/// them, so there is no per-channel audio here to write.
pub struct StemSink {
    dir: PathBuf,
    master: WavSink,
    sources: Vec<WavSink>,
    /// The source being played, an index into `sources`; `None` before
    /// the first and after the limit.
    current: Option<usize>,
    /// The rate the master started at; 0 before that.
    rate: u32,
    /// Interleaved samples submitted so far: what a new source's file is
    /// padded with first.
    samples: u64,
    /// Zeros for the files of sources that are not playing, reused.
    silence: Vec<i16>,
    failed: Option<String>,
}

impl StemSink {
    /// The most source files: a program that restarts the driver without end
    /// goes on into the master only.
    pub const MAX_SOURCES: usize = 64;

    /// Creates `dir` (and its parents) and `master.wav` in it.
    pub fn create(dir: &Path) -> io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        Ok(Self {
            dir: dir.to_path_buf(),
            master: WavSink::create(&dir.join("master.wav"))?,
            sources: Vec::new(),
            current: None,
            rate: 0,
            samples: 0,
            silence: Vec::new(),
            failed: None,
        })
    }

    /// The directory the files are in.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn fail(&mut self, message: String) {
        self.failed.get_or_insert(message);
    }
}

impl AudioSink for StemSink {
    fn start(&mut self, rate: u32) -> io::Result<()> {
        self.master.start(rate)?;
        self.rate = rate;
        Ok(())
    }

    fn begin_source(&mut self) {
        if self.rate == 0 {
            return;
        }
        if self.sources.len() >= Self::MAX_SOURCES {
            self.current = None;
            self.fail(format!(
                "more than {} sources: the rest are in master.wav only",
                Self::MAX_SOURCES
            ));
            return;
        }
        let path = self
            .dir
            .join(format!("source-{}.wav", self.sources.len() + 1));
        let made = WavSink::create(&path).and_then(|mut sink| {
            sink.start(self.rate)?;
            // Silent up to where this source begins.
            let silence = vec![0i16; 4096];
            let mut left = self.samples;
            while left > 0 {
                let n = left.min(silence.len() as u64) as usize;
                sink.submit(&silence[..n]);
                left -= n as u64;
            }
            Ok(sink)
        });
        match made {
            Ok(sink) => {
                self.sources.push(sink);
                self.current = Some(self.sources.len() - 1);
            }
            Err(error) => {
                self.current = None;
                let _ = std::fs::remove_file(&path);
                self.fail(format!("{}: {error}", path.display()));
            }
        }
    }

    fn submit(&mut self, samples: &[i16]) {
        self.master.submit(samples);
        self.samples += samples.len() as u64;
        if self.sources.len() > 1 {
            // Only built when another source's file has to be kept in step.
            self.silence.clear();
            self.silence.resize(samples.len(), 0);
        }
        for (index, source) in self.sources.iter_mut().enumerate() {
            if Some(index) == self.current {
                source.submit(samples);
            } else {
                source.submit(&self.silence);
            }
        }
    }

    fn finish(&mut self) -> io::Result<()> {
        let mut errors = Vec::new();
        if let Err(error) = self.master.finish() {
            errors.push(format!("master.wav: {error}"));
        }
        for (index, source) in self.sources.iter_mut().enumerate() {
            if let Err(error) = source.finish() {
                errors.push(format!("source-{}.wav: {error}", index + 1));
            }
        }
        errors.extend(self.failed.take());
        if errors.is_empty() {
            Ok(())
        } else {
            Err(io::Error::other(errors.join("; ")))
        }
    }
}

/// Writes a 16-bit stereo PCM WAV file. The header is patched with the
/// final sizes at [`AudioSink::finish`] and every second of audio, so a run
/// that is killed leaves a file a player can open.
pub struct WavSink {
    path: PathBuf,
    out: BufWriter<File>,
    rate: u32,
    data_bytes: u64,
    since_patch: u64,
    /// The first write that failed (the disk is full, say), reported by
    /// [`AudioSink::finish`] since [`AudioSink::submit`] cannot.
    failed: Option<io::Error>,
}

impl WavSink {
    /// Creates (truncating) the file; the rate is written once it is known.
    pub fn create(path: &Path) -> io::Result<Self> {
        let mut out = BufWriter::new(File::create(path)?);
        out.write_all(&wav_header(0, 0))?;
        Ok(Self {
            path: path.to_path_buf(),
            out,
            rate: 0,
            data_bytes: 0,
            since_patch: 0,
            failed: None,
        })
    }

    /// The file's path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn patch(&mut self) -> io::Result<()> {
        self.out.flush()?;
        let file = self.out.get_mut();
        file.seek(SeekFrom::Start(0))?;
        file.write_all(&wav_header(self.rate, self.data_bytes))?;
        file.seek(SeekFrom::End(0))?;
        Ok(())
    }
}

/// The 44-byte RIFF/WAVE header of `data_bytes` of 16-bit stereo PCM.
fn wav_header(rate: u32, data_bytes: u64) -> [u8; 44] {
    let data = u32::try_from(data_bytes).unwrap_or(u32::MAX - 36);
    let mut h = [0u8; 44];
    h[0..4].copy_from_slice(b"RIFF");
    h[4..8].copy_from_slice(&(data.saturating_add(36)).to_le_bytes());
    h[8..16].copy_from_slice(b"WAVEfmt ");
    h[16..20].copy_from_slice(&16u32.to_le_bytes());
    h[20..22].copy_from_slice(&1u16.to_le_bytes()); // PCM
    h[22..24].copy_from_slice(&2u16.to_le_bytes()); // channels
    h[24..28].copy_from_slice(&rate.to_le_bytes());
    h[28..32].copy_from_slice(&(rate.saturating_mul(4)).to_le_bytes());
    h[32..34].copy_from_slice(&4u16.to_le_bytes()); // block align
    h[34..36].copy_from_slice(&16u16.to_le_bytes());
    h[36..40].copy_from_slice(b"data");
    h[40..44].copy_from_slice(&data.to_le_bytes());
    h
}

impl AudioSink for WavSink {
    fn start(&mut self, rate: u32) -> io::Result<()> {
        self.rate = rate;
        self.patch()
    }

    fn submit(&mut self, samples: &[i16]) {
        if self.failed.is_some() {
            return;
        }
        let mut bytes = Vec::with_capacity(samples.len() * 2);
        for sample in samples {
            bytes.extend_from_slice(&sample.to_le_bytes());
        }
        if let Err(error) = self.out.write_all(&bytes) {
            self.failed = Some(error);
            return;
        }
        self.data_bytes += bytes.len() as u64;
        self.since_patch += bytes.len() as u64;
        if self.rate != 0 && self.since_patch >= u64::from(self.rate) * 4 {
            self.since_patch = 0;
            if let Err(error) = self.patch() {
                self.failed = Some(error);
            }
        }
    }

    fn finish(&mut self) -> io::Result<()> {
        let patched = self.patch();
        match self.failed.take() {
            Some(error) => Err(error),
            None => patched,
        }
    }
}

impl Drop for WavSink {
    /// A sink dropped without [`AudioSink::finish`], when a run ends in an
    /// error, still leaves a file with its sizes in the header.
    fn drop(&mut self) {
        if self.failed.is_none() {
            let _ = self.patch();
        }
    }
}

/// What a run's audio did, for the exit report.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AudioStats {
    /// The rate the driver ran at, 0 if it never started.
    pub rate: u32,
    /// Passes of the mixing hook that reached the sink.
    pub passes: u64,
    /// Frames (a left and a right sample) given to the sink.
    pub frames: u64,
    /// Passes the pre-timer function asked to skip: the sink got silence.
    pub skipped_passes: u64,
    /// Passes that came more than one period after they were due.
    pub late_passes: u64,
    /// Passes whose buffer was not 16-bit stereo, played as silence.
    pub format_errors: u64,
    /// What the sink counted: audio the device wanted and the driver had not
    /// delivered (silence played), and audio that did not fit.
    pub sink: SinkCounters,
    /// The sink failed to start.
    pub sink_error: Option<String>,
}

/// The `AHIsub_GetAttr` strings, in guest memory.
#[derive(Debug, Clone, Copy)]
struct Strings {
    author: u32,
    copyright: u32,
    version: u32,
    annotation: u32,
    output: u32,
}

/// The one allocation (`AHIsub_AllocAudio` to `AHIsub_FreeAudio`).
#[derive(Debug, Clone, Copy)]
struct Alloc {
    ac: u32,
}

/// The process that plays, and the state of its passes.
#[derive(Debug)]
struct Pump {
    task: u32,
    /// The heap block holding the mixing buffer, and the long-aligned
    /// buffer inside it.
    block: u32,
    buffer: u32,
    capacity_frames: u32,
    /// When the next pass is due, on the run's clock.
    next: Option<Instant>,
    /// The frames of the pass under way.
    frames: u32,
    stopping: bool,
}

/// The audio state of a run; part of [`crate::dosfile::DosState`].
#[derive(Default)]
pub struct AudioState {
    sink: Option<Box<dyn AudioSink>>,
    enabled: bool,
    stats: AudioStats,
    alloc: Option<Alloc>,
    pump: Option<Pump>,
    strings: Option<Strings>,
    started: bool,
}

impl AudioState {
    /// Turns audio on, with `sink` as its hardware.
    pub fn enable(&mut self, sink: Box<dyn AudioSink>) {
        self.sink = Some(sink);
        self.enabled = true;
    }

    /// Whether audio is on.
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// What the audio did so far.
    pub fn stats(&self) -> &AudioStats {
        &self.stats
    }

    /// Ends the audio: closes the sink and returns the stats. The sink's
    /// error, if it failed to close, is in [`AudioStats::sink_error`].
    pub fn finish(&mut self) -> AudioStats {
        if let Some(mut sink) = self.sink.take() {
            if let Err(error) = sink.finish() {
                self.stats.sink_error = Some(error.to_string());
            }
            self.stats.sink = sink.counters();
        }
        self.enabled = false;
        self.stats.clone()
    }
}

/// The name `OpenLibrary` is asked for, as the built-in library's, if it is
/// one of the ways AHI and ARI spell it: `volamos.audio`,
/// `AHI/volamos.audio` or `DEVS:AHI/volamos.audio`, case-insensitively.
pub fn canonical_library_name(name: &str) -> Option<&'static str> {
    let lower = name.to_ascii_lowercase();
    let rest = lower.strip_prefix("devs:").unwrap_or(&lower);
    let rest = rest.strip_prefix("ahi/").unwrap_or(rest);
    (rest == "volamos.audio").then_some("volamos.audio")
}

/// The contents of `DEVS:AudioModes/VOLAMOS`: an IFF `FORM AHIM` whose
/// `AUDN` chunk names the driver and whose one `AUDM` chunk is the mode's tag
/// list (`AHIDB_AudioID`, volume, panning, stereo, no hi-fi, no multiplication
/// table, and the name as an offset into the chunk, which bit 15 of a tag marks).
/// The layout is the one ARI's `mkmodefile.py` writes and its parser reads.
pub fn mode_file() -> Vec<u8> {
    const TAG_BASE: u32 = 0x8000_0000;
    const NAME: &str = "volamos:16 bit stereo++";
    fn chunk(id: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut out = id.to_vec();
        out.extend_from_slice(&(body.len() as u32).to_be_bytes());
        out.extend_from_slice(body);
        if body.len() % 2 == 1 {
            out.push(0);
        }
        out
    }
    let tags: [(u32, u32); 8] = [
        (TAG_BASE + 100, MODE_ID),        // AHIDB_AudioID
        (TAG_BASE + 103, 1),              // AHIDB_Volume
        (TAG_BASE + 104, 1),              // AHIDB_Panning
        (TAG_BASE + 105, 1),              // AHIDB_Stereo
        (TAG_BASE + 106, 0),              // AHIDB_HiFi
        (TAG_BASE + 108, 0),              // AHIDB_MultTable
        (TAG_BASE + 0x8000 + 109, 8 * 8), // AHIDB_Name: offset of the string
        (0, 0),                           // TAG_DONE
    ];
    let mut audm = Vec::new();
    for (tag, data) in tags {
        audm.extend_from_slice(&tag.to_be_bytes());
        audm.extend_from_slice(&data.to_be_bytes());
    }
    audm.extend_from_slice(NAME.as_bytes());
    audm.push(0);
    let mut body = b"AHIM".to_vec();
    body.extend(chunk(b"AUDN", format!("{DRIVER_NAME}\0").as_bytes()));
    body.extend(chunk(b"AUDM", &audm));
    chunk(b"FORM", &body)
}

/// The nearest supported rate to `wanted`, and its index.
fn nearest_rate(wanted: u32) -> (usize, u32) {
    let (index, rate) = RATES
        .iter()
        .copied()
        .enumerate()
        .min_by_key(|(_, rate)| rate.abs_diff(wanted))
        .expect("RATES is not empty");
    (index, rate)
}

macro_rules! lvo {
    ($name:literal, $lvo:expr, [$($arg:expr),*]) => {
        LvoEntry { name: $name, lvo: $lvo, args: &[$($arg),*], private: false }
    };
    (private $name:literal, $lvo:expr) => {
        LvoEntry { name: $name, lvo: $lvo, args: &[], private: true }
    };
}

const fn d(n: u8) -> ArgReg {
    ArgReg::D(DataRegister(n))
}
const fn a(n: u8) -> ArgReg {
    ArgReg::A(AddressRegister(n))
}

/// The `AHIsub_*` vectors of a driver (`pragmas/ahi_sub_pragmas.h` in the
/// toolchain; names and registers are the interface, from AHI's autodocs),
/// and this driver's two private ones, `PumpWait` and `PumpMix`, which its
/// stub calls.
pub static AHISUB_LVOS: &[LvoEntry] = &[
    lvo!("AllocAudio", -30, [a(1), a(2)]),
    lvo!("FreeAudio", -36, [a(2)]),
    lvo!("Disable", -42, [a(2)]),
    lvo!("Enable", -48, [a(2)]),
    lvo!("Start", -54, [d(0), a(2)]),
    lvo!("Update", -60, [d(0), a(2)]),
    lvo!("Stop", -66, [d(0), a(2)]),
    lvo!("SetVol", -72, [d(0), d(1), d(2), a(2), d(3)]),
    lvo!("SetFreq", -78, [d(0), d(1), a(2), d(2)]),
    lvo!("SetSound", -84, [d(0), d(1), d(2), d(3), a(2), d(4)]),
    lvo!("SetEffect", -90, [a(0), a(2)]),
    lvo!("LoadSound", -96, [d(0), d(1), a(0), a(2)]),
    lvo!("UnloadSound", -102, [d(0), a(2)]),
    lvo!("GetAttr", -108, [d(0), d(1), d(2), a(1), a(2)]),
    lvo!("HardwareControl", -114, [d(0), d(1), a(2)]),
    lvo!(private "PumpWait", -120),
    lvo!(private "PumpMix", -126),
];

/// Registers the driver's handlers and writes its pump stub. The library
/// header ([`crate::dispatch`]) and the registry entry
/// ([`crate::dispatch::Runtime::enable_audio`]) are separate, so the driver
/// exists only when audio is on.
pub fn register_audio_handlers<C: Cpu + 'static>(table: &mut LibraryTable<C>, mem: &mut C::Memory) {
    macro_rules! reg {
        ($name:literal, $handler:expr) => {
            table
                .register_by_name(
                    mem,
                    AHISUB_LIBRARY_BASE,
                    AHISUB_LVOS,
                    "volamos.audio",
                    $name,
                    $handler,
                )
                .unwrap_or_else(|e| panic!("{} should be in AHISUB_LVOS: {e}", $name));
        };
    }
    reg!("AllocAudio", alloc_audio_handler::<C>);
    reg!("FreeAudio", free_audio_handler::<C>);
    reg!("Disable", disable_handler::<C>);
    reg!("Enable", enable_handler::<C>);
    reg!("Start", start_handler::<C>);
    reg!("Update", update_handler::<C>);
    reg!("Stop", stop_handler::<C>);
    reg!("SetVol", unknown_handler::<C>);
    reg!("SetFreq", unknown_handler::<C>);
    reg!("SetSound", unknown_handler::<C>);
    reg!("SetEffect", unknown_handler::<C>);
    reg!("LoadSound", unknown_handler::<C>);
    reg!("UnloadSound", unknown_handler::<C>);
    reg!("GetAttr", get_attr_handler::<C>);
    reg!("HardwareControl", hardware_control_handler::<C>);
    reg!("PumpWait", pump_wait_handler::<C>);
    reg!("PumpMix", pump_mix_handler::<C>);

    // The pump's code: loop { PumpWait; if d0 != 0 goto done; Forbid;
    // PumpMix; Permit }. `4.w` is exec's base, `A6` each library's.
    let base_hi = (AHISUB_LIBRARY_BASE >> 16) as u16;
    let base_lo = AHISUB_LIBRARY_BASE as u16;
    let words: [u16; 24] = [
        0x2C7C, base_hi, base_lo, // loop: movea.l #base,a6
        0x4EAE, 0xFF88, //           jsr -120(a6)    PumpWait
        0x4A80, //                   tst.l d0
        0x6600, 0x0020, //           bne.w done
        0x2C78, 0x0004, //           movea.l 4.w,a6
        0x4EAE, 0xFF7C, //           jsr -132(a6)    Forbid
        0x2C7C, base_hi, base_lo, // movea.l #base,a6
        0x4EAE, 0xFF82, //           jsr -126(a6)    PumpMix
        0x2C78, 0x0004, //           movea.l 4.w,a6
        0x4EAE, 0xFF76, //           jsr -138(a6)    Permit
        0x6000, 0xFFD4, //           bra.w loop
        0x4E75, //                   done: rts
    ];
    for (i, word) in words.iter().enumerate() {
        mem.write_u16(PUMP_STUB + 2 * i as u32, *word);
    }
}

/// `AHIsub_AllocAudio` (`A1` = tags, `A2` = `AHIAudioCtrlDrv`): claims the
/// driver for `A2`, rounds `ahiac_MixFreq` to a supported rate, and answers
/// that it mixes with AHI's routines, takes stereo and leaves the timing to
/// the host. `AHISF_ERROR` if audio is off or another allocation holds it.
fn alloc_audio_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let ac = ctx.cpu.address_register(AddressRegister(2));
    if !ctx.dos.audio.enabled || ctx.dos.audio.alloc.is_some() {
        ctx.cpu.set_data_register(DataRegister(0), AHISF_ERROR);
        return Ok(());
    }
    // Once the sink has started at a rate it keeps it (a WAV file has one),
    // and a later allocation is rounded to that rate: "the nearest value
    // that your hardware supports" is, for it, just the one.
    let rate = if ctx.dos.audio.started {
        ctx.dos.audio.stats.rate
    } else {
        nearest_rate(ctx.mem.read_u32(ac + AC_MIX_FREQ)).1
    };
    ctx.mem.write_u32(ac + AC_MIX_FREQ, rate);
    ctx.dos.audio.alloc = Some(Alloc { ac });
    ctx.cpu.set_data_register(
        DataRegister(0),
        AHISF_MIXING | AHISF_TIMING | AHISF_KNOWSTEREO,
    );
    Ok(())
}

/// `AHIsub_FreeAudio` (`A2`): releases the driver if `A2` holds it, stopping
/// the pump if it runs. Called also after a failed `AllocAudio`, by an `A2`
/// that does not hold it: then nothing changes.
fn free_audio_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let ac = ctx.cpu.address_register(AddressRegister(2));
    if ctx.dos.audio.alloc.is_some_and(|alloc| alloc.ac == ac) {
        stop_pump(ctx);
        ctx.dos.audio.alloc = None;
    }
    Ok(())
}

/// `AHIsub_Disable`/`Enable` (`A2`): AHI changes channel data between them,
/// from any task, and expects every register kept. With no interrupts to
/// mask, keeping other tasks out (`Forbid`) is all there is to do.
fn disable_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    ctx.tasks.enter_forbid();
    Ok(())
}

fn enable_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    ctx.tasks.leave_forbid();
    Ok(())
}

/// `AHIsub_Update`: a mixing driver has nothing to refresh.
fn update_handler<C: Cpu>(_ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    Ok(())
}

/// `AHIsub_SetVol`, `SetFreq`, `SetSound`, `SetEffect`, `LoadSound`,
/// `UnloadSound`: AHI does these itself when the driver mixes, and a driver
/// that has not got the hardware for them answers `AHIS_UNKNOWN`.
fn unknown_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    ctx.cpu.set_data_register(DataRegister(0), AHIS_UNKNOWN);
    Ok(())
}

/// `AHIsub_HardwareControl`: no hardware controls; `FALSE`.
fn hardware_control_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    ctx.cpu.set_data_register(DataRegister(0), 0);
    Ok(())
}

/// `AHIsub_Start` (`D0` = flags, `A2`): `AHISF_PLAY` allocates the mixing
/// buffer (`ahiac_BuffSize` bytes, long aligned) and starts the pump process.
/// Recording is not supported (`AHIE_UNKNOWN`).
fn start_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let flags = ctx.cpu.data_register(DataRegister(0));
    let ac = ctx.cpu.address_register(AddressRegister(2));
    let held = ctx.dos.audio.alloc.is_some_and(|alloc| alloc.ac == ac);
    let result = if flags & AHISF_PLAY == 0 || !held {
        AHIE_UNKNOWN
    } else {
        start_pump(ctx, ac)
    };
    ctx.cpu.set_data_register(DataRegister(0), result);
    Ok(())
}

fn start_pump<C: Cpu>(ctx: &mut HandlerContext<'_, C>, ac: u32) -> u32 {
    // A pump still winding down from an earlier Stop is let go: it finds
    // itself stale at its next wake and ends, and its buffer is freed now.
    stop_pump(ctx);
    if let Some(old) = ctx.dos.audio.pump.take() {
        let _ = ctx.heap.free(old.block);
    }
    let rate = ctx.mem.read_u32(ac + AC_MIX_FREQ);
    let size = ctx.mem.read_u32(ac + AC_BUFF_SIZE);
    if rate == 0 || size == 0 {
        return AHIE_UNKNOWN;
    }
    let Ok(block) = ctx.heap.alloc(ctx.mem, size.saturating_add(8)) else {
        return AHIE_NOMEM;
    };
    let buffer = (block + 3) & !3;
    let spec = crate::exectask::SpawnSpec {
        entry: PUMP_STUB,
        stack_size: 32 * 1024,
        name: "volamos.audio".to_string(),
        priority: 60,
        args: None,
        input: None,
        output: None,
        error: 0,
        flags: 0,
        console: None,
        window: None,
        exit_code: 0,
        exit_data: 0,
        current_dir: None,
        home_dir: None,
        copy_vars: false,
        cli_command_name: None,
        seglist: 0,
    };
    let Some(task) = crate::exectask::spawn_process(ctx, spec) else {
        let _ = ctx.heap.free(block);
        return AHIE_NOMEM;
    };
    let audio = &mut ctx.dos.audio;
    if !audio.started {
        audio.started = true;
        if let Some(sink) = audio.sink.as_mut()
            && let Err(error) = sink.start(rate)
        {
            // Said now: the program goes on without sound, and the exit
            // report is a long way off.
            eprintln!("volamos: audio: {error}");
            audio.stats.sink_error = Some(error.to_string());
        }
        audio.stats.rate = rate;
    }
    if let Some(sink) = audio.sink.as_mut() {
        sink.begin_source();
        sink.input_ended(false);
    }
    audio.pump = Some(Pump {
        task,
        block,
        buffer,
        capacity_frames: size / 4,
        next: None,
        frames: 0,
        stopping: false,
    });
    AHIE_OK
}

/// `AHIsub_Stop` (`D0` = flags, `A2`): stops the pump, which ends the next
/// time it wakes (at most one period).
fn stop_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let ac = ctx.cpu.address_register(AddressRegister(2));
    if ctx.dos.audio.alloc.is_some_and(|alloc| alloc.ac == ac) {
        stop_pump(ctx);
    }
    Ok(())
}

/// Tells the pump to end, and wakes it if it is waiting for its next pass.
fn stop_pump<C: Cpu>(ctx: &mut HandlerContext<'_, C>) {
    if let Some(pump) = ctx.dos.audio.pump.as_mut()
        && !pump.stopping
    {
        pump.stopping = true;
        let task = pump.task;
        ctx.timers.remove_delay(task);
        ctx.tasks.wake_task(task);
    }
}

/// `AHIsub_GetAttr` (`D0` = attribute, `D1` = argument, `D2` = default,
/// `A1` = tags, `A2`): what the mode and the driver are. See the autodoc;
/// anything not listed answers the default.
fn get_attr_handler<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let attr = ctx.cpu.data_register(DataRegister(0));
    let arg = ctx.cpu.data_register(DataRegister(1));
    let default = ctx.cpu.data_register(DataRegister(2));
    let value = match attr {
        AHIDB_BITS => 16,
        AHIDB_FREQUENCIES => RATES.len() as u32,
        AHIDB_FREQUENCY => RATES.get(arg as usize).copied().unwrap_or(default),
        AHIDB_INDEX => nearest_rate(arg).0 as u32,
        AHIDB_RECORD | AHIDB_FULLDUPLEX | AHIDB_INPUTS => 0,
        AHIDB_REALTIME | AHIDB_OUTPUTS => 1,
        AHIDB_MIN_OUTPUT_VOLUME
        | AHIDB_MAX_OUTPUT_VOLUME
        | AHIDB_MIN_MONITOR_VOLUME
        | AHIDB_MAX_MONITOR_VOLUME
        | AHIDB_MIN_INPUT_GAIN
        | AHIDB_MAX_INPUT_GAIN => FIXED_ONE,
        AHIDB_AUTHOR | AHIDB_COPYRIGHT | AHIDB_VERSION | AHIDB_ANNOTATION => match strings(ctx) {
            Some(s) => match attr {
                AHIDB_AUTHOR => s.author,
                AHIDB_COPYRIGHT => s.copyright,
                AHIDB_VERSION => s.version,
                _ => s.annotation,
            },
            None => default,
        },
        AHIDB_OUTPUT if arg == 0 => strings(ctx).map_or(default, |s| s.output),
        _ => default,
    };
    ctx.cpu.set_data_register(DataRegister(0), value);
    Ok(())
}

/// The `GetAttr` strings, put in guest memory the first time they are asked
/// for and kept for the run.
fn strings<C: Cpu>(ctx: &mut HandlerContext<'_, C>) -> Option<Strings> {
    if let Some(strings) = ctx.dos.audio.strings {
        return Some(strings);
    }
    let texts: [&[u8]; 5] = [
        b"volamos",
        b"MIT OR Apache-2.0",
        b"volamos.audio 1.0\r\n",
        b"Plays through the host: a WAV file, or the host's audio device.",
        b"Host audio",
    ];
    let total: usize = texts.iter().map(|t| t.len() + 1).sum();
    let block = ctx.heap.alloc(ctx.mem, total as u32).ok()?;
    let mut addrs = [0u32; 5];
    let mut at = block;
    for (i, text) in texts.iter().enumerate() {
        addrs[i] = at;
        for (j, byte) in text.iter().enumerate() {
            ctx.mem.write_u8(at + j as u32, *byte);
        }
        ctx.mem.write_u8(at + text.len() as u32, 0);
        at += text.len() as u32 + 1;
    }
    let strings = Strings {
        author: addrs[0],
        copyright: addrs[1],
        version: addrs[2],
        annotation: addrs[3],
        output: addrs[4],
    };
    ctx.dos.audio.strings = Some(strings);
    Some(strings)
}

/// The stub's wait (private LVO -120): blocks until the next pass is due,
/// like `Delay`, and answers `D0` = 0 to go on and mix, or 1 when the pump
/// is to end (stopped, or no longer the driver's).
fn pump_wait_handler<C: Cpu + 'static>(
    ctx: &mut HandlerContext<'_, C>,
) -> Result<(), DispatchError> {
    let task = ctx.current_task;
    let live = ctx
        .dos
        .audio
        .pump
        .as_ref()
        .is_some_and(|pump| pump.task == task && !pump.stopping);
    if !live {
        retire_pump(ctx, task);
        ctx.cpu.set_data_register(DataRegister(0), 1);
        return Ok(());
    }
    let now = ctx.timers.now();
    let due = {
        let pump = ctx.dos.audio.pump.as_mut().expect("checked live above");
        *pump.next.get_or_insert(now)
    };
    if due > now && crate::dosdate::block_current_for(ctx, due - now) {
        // Blocked: the call is entered again when the task wakes.
        return Ok(());
    }
    ctx.cpu.set_data_register(DataRegister(0), 0);
    Ok(())
}

/// A pump that ends frees its buffer, if the driver's record is still its
/// own (a later `Start` may have replaced it).
fn retire_pump<C: Cpu>(ctx: &mut HandlerContext<'_, C>, task: u32) {
    if ctx
        .dos
        .audio
        .pump
        .as_ref()
        .is_some_and(|pump| pump.task == task)
        && let Some(pump) = ctx.dos.audio.pump.take()
    {
        let _ = ctx.heap.free(pump.block);
        // The last buffer is delivered: a device that runs dry now has
        // reached the end of the audio.
        if let Some(sink) = ctx.dos.audio.sink.as_mut() {
            sink.input_ended(true);
        }
    }
}

/// The stub's pass (private LVO -126): the autodoc's steps 1 to 5.
fn pump_mix_handler<C: Cpu + 'static>(
    ctx: &mut HandlerContext<'_, C>,
) -> Result<(), DispatchError> {
    let task = ctx.current_task;
    let Some(ac) = pass_ac(ctx, task) else {
        return Ok(());
    };
    let hook = ctx.mem.read_u32(ac + AC_PLAYER_FUNC);
    call_hook(ctx, hook, ac, 0, after_player::<C>)
}

/// The `AHIAudioCtrlDrv` of the pass the current task is running, if it is
/// the live pump's.
fn pass_ac<C: Cpu>(ctx: &HandlerContext<'_, C>, task: u32) -> Option<u32> {
    let audio = &ctx.dos.audio;
    let pump = audio.pump.as_ref()?;
    (pump.task == task && !pump.stopping).then_some(())?;
    audio.alloc.map(|alloc| alloc.ac)
}

/// Calls the hook at `hook` (`A0` = hook, `A2` = `ac`, `A1` = `msg`) as
/// guest code and goes on with `then` when it returns; with no hook, at once.
fn call_hook<C: Cpu + 'static>(
    ctx: &mut HandlerContext<'_, C>,
    hook: u32,
    ac: u32,
    msg: u32,
    then: fn(&mut HandlerContext<'_, C>) -> Result<(), DispatchError>,
) -> Result<(), DispatchError> {
    let entry = if hook == 0 {
        0
    } else {
        ctx.mem.read_u32(hook + HOOK_ENTRY)
    };
    if entry == 0 {
        return then(ctx);
    }
    ctx.cpu.set_address_register(AddressRegister(0), hook);
    ctx.cpu.set_address_register(AddressRegister(1), msg);
    ctx.cpu.set_address_register(AddressRegister(2), ac);
    ctx.continuations.trampoline(ctx.cpu, ctx.mem, entry, then);
    Ok(())
}

/// Calls the timer function at `entry` (`A2` = `ac`; the answer is in `D0`)
/// and goes on with `then`; with none, at once.
fn call_timer<C: Cpu + 'static>(
    ctx: &mut HandlerContext<'_, C>,
    entry: u32,
    ac: u32,
    then: fn(&mut HandlerContext<'_, C>) -> Result<(), DispatchError>,
) -> Result<(), DispatchError> {
    if entry == 0 {
        // No pre-timer asks for no skip.
        ctx.cpu.set_data_register(DataRegister(0), 0);
        return then(ctx);
    }
    ctx.cpu.set_address_register(AddressRegister(2), ac);
    ctx.continuations.trampoline(ctx.cpu, ctx.mem, entry, then);
    Ok(())
}

/// Step 2: the pre-timer function.
fn after_player<C: Cpu + 'static>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let task = ctx.current_task;
    let Some(ac) = pass_ac(ctx, task) else {
        return Ok(());
    };
    let entry = ctx.mem.read_u32(ac + AC_PRE_TIMER);
    call_timer(ctx, entry, ac, mix::<C>)
}

/// Step 3: the mixer hook, unless the pre-timer said to skip (its `D0` is
/// TRUE, as a word). Read after the player hook, which may change the length.
fn mix<C: Cpu + 'static>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let task = ctx.current_task;
    let Some(ac) = pass_ac(ctx, task) else {
        return Ok(());
    };
    let skip = ctx.cpu.data_register(DataRegister(0)) & 0xFFFF != 0;
    let wanted = ctx.mem.read_u32(ac + AC_BUFF_SAMPLES);
    let buff_type = ctx.mem.read_u32(ac + AC_BUFF_TYPE) & !AHIST_FLAGS;
    let format_ok = matches!(buff_type, AHIST_M16S | AHIST_S16S);
    let pump = ctx.dos.audio.pump.as_mut().expect("pass_ac found it");
    // `capacity_frames` counts stereo frames (4 bytes); a mono frame is 2.
    let capacity = if buff_type == AHIST_M16S {
        pump.capacity_frames * 2
    } else {
        pump.capacity_frames
    };
    let frames = wanted.min(capacity);
    pump.frames = frames;
    let buffer = pump.buffer;
    if skip || !format_ok {
        if skip {
            ctx.dos.audio.stats.skipped_passes += 1;
        } else {
            ctx.dos.audio.stats.format_errors += 1;
        }
        let frame_bytes = if buff_type == AHIST_M16S { 2 } else { 4 };
        for i in 0..frames * frame_bytes {
            ctx.mem.write_u8(buffer + i, 0);
        }
        return after_mix(ctx);
    }
    let hook = ctx.mem.read_u32(ac + AC_MIXER_FUNC);
    call_hook(ctx, hook, ac, buffer, after_mix::<C>)
}

/// Step 5: the post-timer function.
fn after_mix<C: Cpu + 'static>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let task = ctx.current_task;
    let Some(ac) = pass_ac(ctx, task) else {
        return Ok(());
    };
    let entry = ctx.mem.read_u32(ac + AC_POST_TIMER);
    call_timer(ctx, entry, ac, finish_pass::<C>)
}

/// Step 4, and the books: the buffer goes to the sink (big-endian words to
/// host samples) and the next pass is due one period on.
fn finish_pass<C: Cpu + 'static>(ctx: &mut HandlerContext<'_, C>) -> Result<(), DispatchError> {
    let task = ctx.current_task;
    let Some(ac) = pass_ac(ctx, task) else {
        return Ok(());
    };
    let now = ctx.timers.now();
    let rate = ctx.mem.read_u32(ac + AC_MIX_FREQ).max(1);
    let audio = &mut ctx.dos.audio;
    let pump = audio.pump.as_mut().expect("pass_ac found it");
    let frames = pump.frames;
    // A pass of no frames (the host left `ahiac_BuffSamples` at 0) would be
    // due at once, again and again, and the pump would never let another task
    // run: it takes at least a millisecond.
    let period =
        Duration::from_nanos((u128::from(frames) * 1_000_000_000 / u128::from(rate)) as u64)
            .max(Duration::from_millis(1));
    let due = pump.next.unwrap_or(now);
    if now > due + period {
        audio.stats.late_passes += 1;
    }
    pump.next = Some(due + period);
    let buffer = pump.buffer;
    // A mono mix (16-bit samples, one per frame) plays on both channels.
    let mono = ctx.mem.read_u32(ac + AC_BUFF_TYPE) & !AHIST_FLAGS == AHIST_M16S;
    let samples: Vec<i16> = if mono {
        (0..frames)
            .flat_map(|i| {
                let sample = ctx.mem.read_u16(buffer + 2 * i) as i16;
                [sample, sample]
            })
            .collect()
    } else {
        (0..frames * 2)
            .map(|i| ctx.mem.read_u16(buffer + 2 * i) as i16)
            .collect()
    };
    let audio = &mut ctx.dos.audio;
    if let Some(sink) = audio.sink.as_mut() {
        sink.submit(&samples);
    }
    audio.stats.passes += 1;
    audio.stats.frames += u64::from(frames);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_library_name_is_found_however_ahi_and_ari_spell_it() {
        for name in [
            "volamos.audio",
            "VOLAMOS.AUDIO",
            "AHI/volamos.audio",
            "DEVS:AHI/volamos.audio",
            "devs:ahi/Volamos.Audio",
        ] {
            assert_eq!(
                canonical_library_name(name),
                Some("volamos.audio"),
                "{name}"
            );
        }
        for name in [
            "paula.audio",
            "DEVS:AHI/paula.audio",
            "SYS:volamos.audio",
            "volamos",
        ] {
            assert_eq!(canonical_library_name(name), None, "{name}");
        }
    }

    /// Records what it is given, to see a tee's fan-out.
    #[derive(Default)]
    struct Recorder {
        log: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        counters: SinkCounters,
        fail_start: bool,
    }

    impl AudioSink for Recorder {
        fn start(&mut self, rate: u32) -> io::Result<()> {
            self.log.lock().unwrap().push(format!("start {rate}"));
            if self.fail_start {
                return Err(io::Error::other("no device"));
            }
            Ok(())
        }
        fn submit(&mut self, samples: &[i16]) {
            self.log
                .lock()
                .unwrap()
                .push(format!("submit {}", samples.len()));
        }
        fn finish(&mut self) -> io::Result<()> {
            self.log.lock().unwrap().push("finish".to_string());
            Ok(())
        }
        fn counters(&self) -> SinkCounters {
            self.counters
        }
        fn input_ended(&mut self, ended: bool) {
            self.log.lock().unwrap().push(format!("ended {ended}"));
        }
    }

    #[test]
    fn a_tee_gives_every_sink_everything_and_adds_up_their_counters() {
        let (a_log, b_log) = (Default::default(), Default::default());
        let a = Recorder {
            log: std::sync::Arc::clone(&a_log),
            counters: SinkCounters {
                underruns: 1,
                underrun_frames: 10,
                overruns: 0,
                overrun_frames: 0,
            },
            fail_start: true,
        };
        let b = Recorder {
            log: std::sync::Arc::clone(&b_log),
            counters: SinkCounters {
                underruns: 2,
                underrun_frames: 5,
                overruns: 3,
                overrun_frames: 7,
            },
            fail_start: false,
        };
        let mut tee = TeeSink::new(vec![Box::new(a), Box::new(b)]);
        // The first sink failing to start leaves it out; the second carries on,
        // and the failure is reported at the end.
        tee.start(44100).unwrap();
        tee.submit(&[1, 2, 3, 4]);
        tee.input_ended(true);
        let error = tee.finish().unwrap_err();
        assert!(error.to_string().contains("no device"), "{error}");
        assert_eq!(*a_log.lock().unwrap(), ["start 44100"]);
        assert_eq!(
            *b_log.lock().unwrap(),
            ["start 44100", "submit 4", "ended true", "finish"]
        );
        // Only the sink still in the tee counts.
        let c = tee.counters();
        assert_eq!(
            (c.underruns, c.underrun_frames, c.overruns, c.overrun_frames),
            (2, 5, 3, 7)
        );
    }

    #[test]
    fn a_tee_whose_sinks_all_fail_to_start_fails() {
        let log = std::sync::Arc::<std::sync::Mutex<Vec<String>>>::default();
        let only = Recorder {
            log,
            counters: SinkCounters::default(),
            fail_start: true,
        };
        let mut tee = TeeSink::new(vec![Box::new(only)]);
        assert!(tee.start(8000).is_err());
    }

    #[test]
    fn nearest_rate_rounds_to_a_supported_one() {
        assert_eq!(nearest_rate(44100), (5, 44100));
        assert_eq!(nearest_rate(44000), (5, 44100));
        assert_eq!(nearest_rate(1), (0, 8000));
        assert_eq!(nearest_rate(96000), (6, 48000));
        assert_eq!(nearest_rate(20000), (3, 22050));
    }

    #[test]
    fn the_mode_file_has_the_layout_ari_reads() {
        let file = mode_file();
        assert_eq!(&file[0..4], b"FORM");
        let form = u32::from_be_bytes(file[4..8].try_into().unwrap()) as usize;
        assert_eq!(form + 8, file.len(), "FORM length covers the file");
        assert_eq!(&file[8..12], b"AHIM");
        // AUDN "volamos\0" (8 bytes), then AUDM.
        assert_eq!(&file[12..16], b"AUDN");
        assert_eq!(u32::from_be_bytes(file[16..20].try_into().unwrap()), 8);
        assert_eq!(&file[20..28], b"volamos\0");
        assert_eq!(&file[28..32], b"AUDM");
        let len = u32::from_be_bytes(file[32..36].try_into().unwrap()) as usize;
        let audm = &file[36..36 + len];
        // The first tag is the audio ID, and the name tag's offset lands
        // on the string, after the 8 tag items.
        let tag = |i: usize| {
            (
                u32::from_be_bytes(audm[i * 8..i * 8 + 4].try_into().unwrap()),
                u32::from_be_bytes(audm[i * 8 + 4..i * 8 + 8].try_into().unwrap()),
            )
        };
        assert_eq!(tag(0), (0x8000_0064, MODE_ID));
        assert_eq!(tag(3), (0x8000_0069, 1), "stereo");
        assert_eq!(tag(4), (0x8000_006a, 0), "no hi-fi");
        assert_eq!(tag(6), (0x8000_806d, 64), "name, relocatable");
        assert_eq!(tag(7), (0, 0), "TAG_DONE");
        assert_eq!(&audm[64..], b"volamos:16 bit stereo++\0");
        // Chunk bodies of odd length are padded, so the whole file is even.
        assert_eq!(file.len() % 2, 0);
    }

    fn read_wav_samples(path: &Path) -> Vec<i16> {
        let bytes = std::fs::read(path).unwrap();
        bytes[44..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| i16::from_le_bytes(*b))
            .collect()
    }

    /// Every stem is as long as the master and lined up with it: a source is silent
    /// where another's audio is, and a source that begins late is padded first.
    #[test]
    fn stems_are_aligned_with_the_master_and_sum_to_it() {
        let dir = std::env::temp_dir().join(format!("volamos-stems-test-{}", std::process::id()));
        let mut sink = StemSink::create(&dir).unwrap();
        sink.start(22050).unwrap();
        sink.begin_source();
        sink.submit(&[1, 2, 3, 4]);
        sink.begin_source();
        sink.submit(&[5, 6]);
        sink.finish().unwrap();
        assert_eq!(
            read_wav_samples(&dir.join("master.wav")),
            [1, 2, 3, 4, 5, 6]
        );
        assert_eq!(
            read_wav_samples(&dir.join("source-1.wav")),
            [1, 2, 3, 4, 0, 0]
        );
        assert_eq!(
            read_wav_samples(&dir.join("source-2.wav")),
            [0, 0, 0, 0, 5, 6]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_wav_file_has_a_correct_header_and_the_samples() {
        let dir = std::env::temp_dir().join(format!("volamos-wav-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("out.wav");
        let mut sink = WavSink::create(&path).unwrap();
        sink.start(44100).unwrap();
        sink.submit(&[1, -1, 256, -256]);
        sink.submit(&[i16::MAX, i16::MIN]);
        sink.finish().unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(u32::from_le_bytes(bytes[4..8].try_into().unwrap()), 36 + 12);
        assert_eq!(&bytes[8..16], b"WAVEfmt ");
        assert_eq!(
            u16::from_le_bytes(bytes[22..24].try_into().unwrap()),
            2,
            "stereo"
        );
        assert_eq!(u32::from_le_bytes(bytes[24..28].try_into().unwrap()), 44100);
        assert_eq!(
            u32::from_le_bytes(bytes[28..32].try_into().unwrap()),
            176400
        );
        assert_eq!(u16::from_le_bytes(bytes[34..36].try_into().unwrap()), 16);
        assert_eq!(&bytes[36..40], b"data");
        assert_eq!(u32::from_le_bytes(bytes[40..44].try_into().unwrap()), 12);
        assert_eq!(
            &bytes[44..],
            &[1, 0, 255, 255, 0, 1, 0, 255, 255, 127, 0, 128]
        );
    }

    #[test]
    fn a_wav_sink_dropped_without_finish_still_leaves_a_sized_file() {
        let dir = std::env::temp_dir().join(format!("volamos-wav-drop-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("drop.wav");
        let mut sink = WavSink::create(&path).unwrap();
        sink.start(8000).unwrap();
        sink.submit(&[1, 2, 3, 4]);
        drop(sink);
        let bytes = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(u32::from_le_bytes(bytes[40..44].try_into().unwrap()), 8);
        assert_eq!(bytes.len(), 44 + 8);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_wav_sink_that_cannot_write_says_so_when_it_finishes() {
        // /dev/full accepts the open and fails every write.
        let mut sink = WavSink {
            path: PathBuf::from("/dev/full"),
            out: BufWriter::new(File::create("/dev/full").unwrap()),
            rate: 8000,
            data_bytes: 0,
            since_patch: 0,
            failed: None,
        };
        sink.submit(&vec![0i16; 1 << 16]);
        assert!(sink.finish().is_err());
    }

    #[test]
    fn a_wav_header_is_patched_as_audio_goes_so_a_killed_run_leaves_a_usable_file() {
        let dir = std::env::temp_dir().join(format!("volamos-wav-live-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("live.wav");
        let mut sink = WavSink::create(&path).unwrap();
        sink.start(8000).unwrap();
        // More than a second of 8 kHz stereo: enough to trigger the patch.
        sink.submit(&vec![0i16; 8000 * 2 + 2]);
        let bytes = std::fs::read(&path).unwrap();
        let data = u32::from_le_bytes(bytes[40..44].try_into().unwrap());
        drop(sink);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(data, (8000 * 2 + 2) * 2, "header already holds the size");
    }
}
