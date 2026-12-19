//! Live audio output through the host's audio device (`--audio`, issue #629),
//! with the `host-audio` cargo feature.
//!
//! [`HostSink`] is an [`crate::audio::AudioSink`] whose frames go through a
//! [`crate::audioring::LiveRing`] to the default output device, opened with
//! `cpal` at the device's own configuration (the ring resamples to its rate,
//! and its channels beyond the first two are silent). The stream lives on a
//! thread of its own: `cpal`'s stream types are not `Send` on every platform,
//! and the runtime's are.

use std::io;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample, Stream, StreamConfig};

use crate::audio::{AudioSink, SinkCounters};
use crate::audioring::LiveRing;

/// How long [`HostSink::finish`] lets what is buffered play out.
const DRAIN_LIMIT: Duration = Duration::from_millis(600);
/// How long the device is left running after the ring has run dry: frames
/// already in its own buffer (typically 10 to 100 ms on macOS and Linux)
/// still have to come out, or the end of a short sound is cut off.
const DEVICE_TAIL: Duration = Duration::from_millis(150);

/// See the module docs.
pub struct HostSink {
    ring: Option<Arc<Mutex<LiveRing>>>,
    errors: Arc<Mutex<Option<String>>>,
    stop: Option<mpsc::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl HostSink {
    /// A sink that has not opened the device yet: that is [`AudioSink::start`],
    /// when the rate is known.
    pub fn new() -> Self {
        Self {
            ring: None,
            errors: Arc::default(),
            stop: None,
            thread: None,
        }
    }
}

impl Default for HostSink {
    fn default() -> Self {
        Self::new()
    }
}

fn describe(error: impl std::fmt::Display) -> io::Error {
    io::Error::other(error.to_string())
}

/// Opens the default output device and starts a stream that pulls from
/// `ring`; returns the stream (to keep alive).
fn open_stream(
    ring: Arc<Mutex<LiveRing>>,
    errors: Arc<Mutex<Option<String>>>,
) -> io::Result<Stream> {
    let host = cpal::default_host();
    let device = host
        .default_output_device()
        .ok_or_else(|| describe("no default audio output device"))?;
    let supported = device.default_output_config().map_err(describe)?;
    let format = supported.sample_format();
    let config: StreamConfig = supported.into();
    match format {
        SampleFormat::F32 => build::<f32>(&device, config, ring, errors),
        SampleFormat::F64 => build::<f64>(&device, config, ring, errors),
        SampleFormat::I8 => build::<i8>(&device, config, ring, errors),
        SampleFormat::I16 => build::<i16>(&device, config, ring, errors),
        SampleFormat::I32 => build::<i32>(&device, config, ring, errors),
        SampleFormat::I64 => build::<i64>(&device, config, ring, errors),
        SampleFormat::U8 => build::<u8>(&device, config, ring, errors),
        SampleFormat::U16 => build::<u16>(&device, config, ring, errors),
        SampleFormat::U32 => build::<u32>(&device, config, ring, errors),
        SampleFormat::U64 => build::<u64>(&device, config, ring, errors),
        other => Err(describe(format!("unsupported sample format {other}"))),
    }
}

fn build<T>(
    device: &cpal::Device,
    config: StreamConfig,
    ring: Arc<Mutex<LiveRing>>,
    errors: Arc<Mutex<Option<String>>>,
) -> io::Result<Stream>
where
    T: SizedSample + FromSample<f32>,
{
    let channels = usize::from(config.channels).max(1);
    let rate = config.sample_rate;
    let mut scratch: Vec<[f32; 2]> = Vec::new();
    let stream = device
        .build_output_stream(
            config,
            move |data: &mut [T], _| {
                let frames = data.len() / channels;
                scratch.resize(frames, [0.0; 2]);
                if let Ok(mut ring) = ring.lock() {
                    ring.pull(&mut scratch, rate);
                } else {
                    scratch.fill([0.0; 2]);
                }
                for (frame, out) in scratch.iter().zip(data.chunks_mut(channels)) {
                    for (ch, sample) in out.iter_mut().enumerate() {
                        let value = match (channels, ch) {
                            // Mono: both channels mixed.
                            (1, _) => (frame[0] + frame[1]) * 0.5,
                            (_, 0) => frame[0],
                            (_, 1) => frame[1],
                            _ => 0.0,
                        };
                        *sample = T::from_sample(value);
                    }
                }
            },
            move |error| {
                // The first is said and kept for the exit report; a device
                // that goes on failing is not said again.
                if let Ok(mut first) = errors.lock()
                    && first.is_none()
                {
                    eprintln!("volamos: audio: {error}");
                    *first = Some(error.to_string());
                }
            },
            None,
        )
        .map_err(describe)?;
    stream.play().map_err(describe)?;
    Ok(stream)
}

impl AudioSink for HostSink {
    fn start(&mut self, rate: u32) -> io::Result<()> {
        let ring = Arc::new(Mutex::new(LiveRing::new(rate)));
        let (stop, wait) = mpsc::channel::<()>();
        let (ready, started) = mpsc::channel::<io::Result<()>>();
        let thread_ring = Arc::clone(&ring);
        let thread_errors = Arc::clone(&self.errors);
        let thread = std::thread::Builder::new()
            .name("volamos-audio".to_string())
            .spawn(move || match open_stream(thread_ring, thread_errors) {
                Ok(stream) => {
                    let _ = ready.send(Ok(()));
                    // The stream plays until it is told to stop.
                    let _ = wait.recv();
                    drop(stream);
                }
                Err(error) => {
                    let _ = ready.send(Err(error));
                }
            })?;
        match started.recv() {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                let _ = thread.join();
                return Err(error);
            }
            Err(_) => return Err(describe("the audio thread ended before it started")),
        }
        self.ring = Some(ring);
        self.stop = Some(stop);
        self.thread = Some(thread);
        Ok(())
    }

    fn submit(&mut self, samples: &[i16]) {
        if let Some(ring) = &self.ring
            && let Ok(mut ring) = ring.lock()
        {
            ring.push(samples);
        }
    }

    fn input_ended(&mut self, ended: bool) {
        if let Some(ring) = &self.ring
            && let Ok(mut ring) = ring.lock()
        {
            ring.set_ended(ended);
        }
    }

    fn counters(&self) -> SinkCounters {
        self.ring
            .as_ref()
            .and_then(|ring| ring.lock().ok())
            .map(|ring| {
                let c = ring.counters();
                SinkCounters {
                    underruns: c.underruns,
                    underrun_frames: c.underrun_frames,
                    overruns: c.overruns,
                    overrun_frames: c.overrun_frames,
                }
            })
            .unwrap_or_default()
    }

    fn finish(&mut self) -> io::Result<()> {
        // What is buffered gets to play, for a moment, and running dry now is
        // the end of the audio.
        if let Some(ring) = &self.ring {
            if let Ok(mut ring) = ring.lock() {
                ring.set_ended(true);
            }
            let until = Instant::now() + DRAIN_LIMIT;
            while Instant::now() < until && ring.lock().is_ok_and(|ring| ring.buffered() > 1) {
                std::thread::sleep(Duration::from_millis(10));
            }
            if ring.lock().is_ok_and(|ring| ring.has_played()) {
                std::thread::sleep(DEVICE_TAIL);
            }
        }
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        match self.errors.lock().ok().and_then(|mut e| e.take()) {
            Some(error) => Err(describe(error)),
            None => Ok(()),
        }
    }
}
