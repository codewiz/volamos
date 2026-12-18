//! The buffer between the driver's passes and an audio device's callback
//! (issue #629): [`LiveRing`].
//!
//! The driver ([`crate::audio`]) hands over a buffer of stereo frames every few
//! milliseconds, at the rate AHI chose, on the run's clock; a device takes
//! frames when *its* clock says so, in callbacks of whatever size, at whatever
//! rate it runs at. This holds the frames in between and resamples (linearly)
//! when the rates differ, which is the usual case: AHI programs play at 44100
//! or 22050 Hz and a host device at 48000.
//!
//! It is pure, so its behaviour is tested here without a device. What it
//! counts is what a listener hears: an **underrun** is the device wanting
//! frames the driver has not delivered (silence is played instead; counted
//! once per run of missing frames, with the frames), an **overrun** is the
//! driver delivering more than the ring holds (the new frames are dropped).
//! Playback is not started until a little audio is buffered, so the start is
//! not an underrun.

use std::collections::VecDeque;

/// How much audio the ring may hold before it drops new frames, as a
/// fraction of a second.
const CAPACITY_SECONDS: f64 = 0.5;
/// How much it holds before playback starts, as a fraction of a second.
const PREFILL_SECONDS: f64 = 0.05;

/// What the ring counted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LiveCounters {
    /// Runs of missing frames the device met after playback had started.
    pub underruns: u64,
    /// Frames of silence played in them.
    pub underrun_frames: u64,
    /// Times the driver delivered a buffer the ring had no room for.
    pub overruns: u64,
    /// Frames dropped in them.
    pub overrun_frames: u64,
}

/// See the module docs.
#[derive(Debug)]
pub struct LiveRing {
    frames: VecDeque<[i16; 2]>,
    /// The rate the frames were mixed at.
    rate: u32,
    /// How far, in source frames, the output position is past `frames[0]`.
    position: f64,
    capacity: usize,
    prefill: usize,
    playing: bool,
    /// Playback has started at least once, so waiting for the buffer is a
    /// gap and not the start.
    started_once: bool,
    starved: bool,
    /// The driver has delivered its last buffer: running dry after that is
    /// the end of the audio, not an underrun.
    ended: bool,
    counters: LiveCounters,
}

impl LiveRing {
    /// A ring for frames mixed at `rate` Hz.
    pub fn new(rate: u32) -> Self {
        let rate_f = f64::from(rate.max(1));
        Self {
            frames: VecDeque::new(),
            rate,
            position: 0.0,
            capacity: (rate_f * CAPACITY_SECONDS).ceil() as usize,
            prefill: (rate_f * PREFILL_SECONDS).ceil() as usize,
            playing: false,
            started_once: false,
            starved: false,
            ended: false,
            counters: LiveCounters::default(),
        }
    }

    /// Adds the driver's frames (interleaved left, right), dropping what does
    /// not fit.
    pub fn push(&mut self, samples: &[i16]) {
        let room = self.capacity.saturating_sub(self.frames.len());
        let incoming = samples.len() / 2;
        if incoming > room {
            self.counters.overruns += 1;
            self.counters.overrun_frames += (incoming - room) as u64;
        }
        for pair in samples.as_chunks::<2>().0.iter().take(room) {
            self.frames.push_back(*pair);
        }
    }

    /// Fills `out` (frames of left and right, as floats in -1.0..1.0) for a
    /// device running at `device_rate` Hz, taking from the ring at the source
    /// rate and interpolating. Frames the ring cannot give are silence.
    pub fn pull(&mut self, out: &mut [[f32; 2]], device_rate: u32) {
        if !self.playing {
            if self.frames.len() < self.prefill {
                out.fill([0.0; 2]);
                // Waiting for the buffer to refill after it ran dry is
                // silence played where audio was due.
                if self.started_once && !self.ended {
                    self.counters.underrun_frames += out.len() as u64;
                }
                return;
            }
            self.playing = true;
            self.started_once = true;
        }
        let step = f64::from(self.rate) / f64::from(device_rate.max(1));
        let to_f32 = |s: i16| f32::from(s) / 32768.0;
        for frame in out.iter_mut() {
            // Interpolating between frames[0] and frames[1] needs both; the
            // last frame of the audio is played as it is.
            if self.frames.len() < 2 {
                if self.ended
                    && let Some(last) = self.frames.pop_front()
                {
                    *frame = [to_f32(last[0]), to_f32(last[1])];
                    continue;
                }
                *frame = [0.0; 2];
                if !self.ended {
                    if !self.starved {
                        self.starved = true;
                        self.counters.underruns += 1;
                    }
                    self.counters.underrun_frames += 1;
                    // Played again only once it has refilled, so a driver
                    // that is a little late is one gap and not a stutter.
                    self.playing = false;
                }
                continue;
            }
            self.starved = false;
            let (a, b) = (self.frames[0], self.frames[1]);
            let t = self.position as f32;
            for ch in 0..2 {
                let (x, y) = (to_f32(a[ch]), to_f32(b[ch]));
                frame[ch] = x + (y - x) * t;
            }
            self.position += step;
            while self.position >= 1.0 && self.frames.len() > 1 {
                self.position -= 1.0;
                self.frames.pop_front();
            }
        }
    }

    /// Whether more frames will come: with none (`ended`), what the device
    /// finds missing is the end of the audio, and audio shorter than the
    /// prefill still plays.
    pub fn set_ended(&mut self, ended: bool) {
        self.ended = ended;
        if ended {
            self.playing = true;
        }
    }

    /// Frames still waiting to be played.
    pub fn buffered(&self) -> usize {
        self.frames.len()
    }

    /// What was counted so far.
    pub fn counters(&self) -> LiveCounters {
        self.counters
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ramp(n: usize) -> Vec<i16> {
        (0..n).flat_map(|i| [i as i16, -(i as i16)]).collect()
    }

    #[test]
    fn nothing_plays_until_a_little_is_buffered_and_that_is_not_an_underrun() {
        let mut ring = LiveRing::new(1000);
        let mut out = [[1.0f32; 2]; 10];
        ring.pull(&mut out, 1000);
        assert!(
            out.iter().all(|f| *f == [0.0, 0.0]),
            "silence before the prefill"
        );
        assert_eq!(ring.counters(), LiveCounters::default());
        ring.push(&ramp(10)); // 10 frames: still under the 50 ms (50 frame) prefill
        ring.pull(&mut out, 1000);
        assert!(out.iter().all(|f| *f == [0.0, 0.0]));
        assert_eq!(ring.counters().underruns, 0);
    }

    #[test]
    fn frames_come_out_in_order_at_the_same_rate() {
        let mut ring = LiveRing::new(1000);
        ring.push(&ramp(100));
        let mut out = [[0.0f32; 2]; 4];
        ring.pull(&mut out, 1000);
        for (i, frame) in out.iter().enumerate() {
            assert!(
                (frame[0] - i as f32 / 32768.0).abs() < 1e-7,
                "{i}: {frame:?}"
            );
            assert!((frame[1] + i as f32 / 32768.0).abs() < 1e-7);
        }
        assert_eq!(ring.counters(), LiveCounters::default());
    }

    #[test]
    fn a_faster_device_gets_interpolated_frames() {
        let mut ring = LiveRing::new(1000);
        ring.push(&ramp(100));
        let mut out = [[0.0f32; 2]; 4];
        ring.pull(&mut out, 2000); // twice the rate: every source frame twice over
        let expect = [0.0, 0.5, 1.0, 1.5];
        for (frame, want) in out.iter().zip(expect) {
            assert!(
                (frame[0] - want / 32768.0).abs() < 1e-7,
                "{frame:?} want {want}"
            );
        }
    }

    #[test]
    fn a_slower_device_skips_frames() {
        let mut ring = LiveRing::new(2000);
        ring.push(&ramp(100));
        let mut out = [[0.0f32; 2]; 3];
        ring.pull(&mut out, 1000); // half the rate: every second source frame
        for (i, frame) in out.iter().enumerate() {
            assert!(
                (frame[0] - (2 * i) as f32 / 32768.0).abs() < 1e-7,
                "{frame:?}"
            );
        }
    }

    #[test]
    fn running_dry_after_playback_started_is_one_underrun_with_its_frames() {
        let mut ring = LiveRing::new(1000);
        ring.push(&ramp(60)); // over the prefill
        let mut out = [[0.0f32; 2]; 100];
        ring.pull(&mut out, 1000);
        // 59 frames could be interpolated (the last needs a successor).
        let counters = ring.counters();
        assert_eq!(counters.underruns, 1);
        assert_eq!(counters.underrun_frames, 41);
        // More missing frames in the same run are the same underrun.
        ring.pull(&mut out, 1000);
        assert_eq!(ring.counters().underruns, 1);
        // Fed again past the prefill, and starved again: a second one.
        ring.push(&ramp(60));
        ring.pull(&mut out, 1000);
        assert_eq!(ring.counters().underruns, 2);
    }

    #[test]
    fn after_running_dry_it_waits_for_the_buffer_to_refill_instead_of_stuttering() {
        let mut ring = LiveRing::new(1000);
        ring.push(&ramp(60));
        let mut out = [[0.0f32; 2]; 100];
        ring.pull(&mut out, 1000); // runs dry: one underrun
        assert_eq!(ring.counters().underruns, 1);
        // A little arrives, under the 50-frame prefill: it is held, silence is
        // played, and that is not another underrun.
        ring.push(&[1000i16; 60]); // 30 frames
        let mut quiet = [[1.0f32; 2]; 10];
        ring.pull(&mut quiet, 1000);
        assert!(quiet.iter().all(|f| *f == [0.0, 0.0]));
        assert_eq!(ring.counters().underruns, 1);
        // Once it has refilled, it plays again.
        ring.push(&[1000i16; 60]); // 30 more
        let mut again = [[0.0f32; 2]; 4];
        ring.pull(&mut again, 1000);
        assert!((again[1][0] - 1000.0 / 32768.0).abs() < 1e-6, "{again:?}");
    }

    #[test]
    fn the_last_frame_of_the_audio_is_played() {
        let mut ring = LiveRing::new(1000);
        ring.push(&ramp(3));
        ring.set_ended(true);
        let mut out = [[0.0f32; 2]; 4];
        ring.pull(&mut out, 1000);
        // Frames 0, 1 and 2 of the ramp, then silence.
        assert!((out[2][0] - 2.0 / 32768.0).abs() < 1e-7, "{out:?}");
        assert_eq!(out[3], [0.0, 0.0]);
        assert_eq!(ring.buffered(), 0);
    }

    #[test]
    fn running_dry_after_the_last_buffer_is_the_end_not_an_underrun() {
        let mut ring = LiveRing::new(1000);
        ring.push(&ramp(60));
        ring.set_ended(true);
        let mut out = [[0.0f32; 2]; 100];
        ring.pull(&mut out, 1000);
        assert_eq!(ring.counters(), LiveCounters::default());
    }

    #[test]
    fn audio_shorter_than_the_prefill_still_plays_once_the_input_has_ended() {
        let mut ring = LiveRing::new(1000);
        ring.push(&ramp(10));
        let mut out = [[0.0f32; 2]; 4];
        ring.pull(&mut out, 1000);
        assert_eq!(out[1], [0.0, 0.0], "not started: under the prefill");
        ring.set_ended(true);
        ring.pull(&mut out, 1000);
        assert!(out[1][0] > 0.0, "{:?}", out[1]);
    }

    #[test]
    fn more_than_the_ring_holds_is_dropped_and_counted() {
        let mut ring = LiveRing::new(100); // holds 50 frames
        ring.push(&ramp(40));
        ring.push(&ramp(40));
        assert_eq!(ring.buffered(), 50);
        let counters = ring.counters();
        assert_eq!((counters.overruns, counters.overrun_frames), (1, 30));
    }
}
