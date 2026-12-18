//! The clock a run's guest-visible waiting is measured against (issue #629).
//!
//! A `Delay`, a `timer.device` request, the scheduler's quantum and the
//! interval at which a task with a `tc_Launch` is interrupted are all
//! deadlines. They used to be host [`Instant`]s, even under `--clock-mhz`,
//! where `ReadEClock` reports *emulated* time: a program that slept for a
//! second and read the E-clock before and after saw almost no time pass, and
//! which task ran when depended on how fast the host was. Anything that wants
//! a reproducible run (an audio capture compared with a golden file, say)
//! needs those deadlines in the same time as the E-clock.
//!
//! [`RunClock`] is that one clock. Without `--clock-mhz` it is the host's
//! [`Instant::now`], and waiting is [`std::thread::sleep`]: nothing changes.
//! With `--clock-mhz` it is *emulated* time, and the runtime decides what that
//! is:
//!
//! - `now()` is a fixed base [`Instant`] plus the emulated cycles run so far
//!   (the CPU publishes them after each batch) divided by the clock rate, plus
//!   any idle time already skipped. The values are real `Instant`s, so the
//!   timer code compares, adds and subtracts them as before, only in
//!   emulated time.
//! - Waiting does not sleep. When every task is blocked and the next event is
//!   a deadline, [`RunClock::sleep_until`] advances the clock to it by adding
//!   the cycles that span would have taken, which the CPU counts as emulated
//!   cycles too ([`Cpu::emulated_cycles`](crate::cpu::Cpu::emulated_cycles)).
//!   A `Delay(50)` therefore costs the host nothing, and the E-clock a guest
//!   reads before and after it differs by one second, as it would on the
//!   machine being modelled.
//!
//! What stays on the host's clock, because it is real I/O and not emulated
//! hardware: `bsdsocket.library`'s waits and timeouts, the terminal's key
//! repeat and escape-sequence timeouts, and `DateStamp`/`GetSysTime` (the
//! wall-clock date, which `--date` seeds). A program that sleeps on a socket
//! under `--clock-mhz` still waits for the real network.
//!
//! The clock is shared: [`crate::backend::M68kCpu`] owns it and publishes the
//! cycle count, [`crate::exectask::PendingTimers`] and the run loop read it
//! through a clone ([`Cpu::run_clock`](crate::cpu::Cpu::run_clock)), so the
//! order in which `--clock-mhz` is set and the runtime built does not matter.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// How far ahead emulated time is allowed to reach (a century): a bound that
/// no `Instant` arithmetic can overflow, for a guest that waits for years.
const FAR: Duration = Duration::from_secs(100 * 365 * 24 * 3600);

/// See the module docs.
#[derive(Clone, Debug)]
pub struct RunClock(Arc<Shared>);

#[derive(Debug)]
struct Shared {
    /// What emulated time is counted from.
    base: Instant,
    /// The emulated clock rate in Hz as `f64` bits, or `0` when the clock is
    /// the host's.
    hz_bits: AtomicU64,
    /// Cycles the CPU has run, as last published.
    cycles: AtomicU64,
    /// Cycles skipped while waiting for a deadline with nothing to run.
    idle_cycles: AtomicU64,
}

impl RunClock {
    /// The host's clock, until [`Self::set_hz`] says otherwise.
    pub fn host() -> Self {
        Self(Arc::new(Shared {
            base: Instant::now(),
            hz_bits: AtomicU64::new(0),
            cycles: AtomicU64::new(0),
            idle_cycles: AtomicU64::new(0),
        }))
    }

    /// Makes the clock emulated, at `hz` cycles a second (`--clock-mhz`), or
    /// the host's again for `None`.
    pub fn set_hz(&self, hz: Option<f64>) {
        let bits = hz.filter(|hz| *hz > 0.0).map_or(0, f64::to_bits);
        self.0.hz_bits.store(bits, Ordering::Relaxed);
    }

    /// The emulated clock rate, `None` while the clock is the host's.
    pub fn hz(&self) -> Option<f64> {
        match self.0.hz_bits.load(Ordering::Relaxed) {
            0 => None,
            bits => Some(f64::from_bits(bits)),
        }
    }

    /// Whether time is emulated.
    pub fn is_emulated(&self) -> bool {
        self.hz().is_some()
    }

    /// Publishes the cycles the CPU has run, which is what advances emulated
    /// time while the guest executes.
    pub fn publish_cycles(&self, cycles: u64) {
        self.0.cycles.store(cycles, Ordering::Relaxed);
    }

    /// Cycles skipped while idle so far, which the CPU adds to its own count.
    pub fn idle_cycles(&self) -> u64 {
        self.0.idle_cycles.load(Ordering::Relaxed)
    }

    /// The time now: the host's, or the emulated clock's.
    pub fn now(&self) -> Instant {
        match self.hz() {
            None => Instant::now(),
            Some(hz) => {
                let cycles = self
                    .0
                    .cycles
                    .load(Ordering::Relaxed)
                    .saturating_add(self.idle_cycles());
                // Saturating: a guest can ask to wait for 2^32 seconds, and
                // neither the `Duration` nor the `Instant` may overflow.
                let span = Duration::try_from_secs_f64(cycles as f64 / hz)
                    .unwrap_or(FAR)
                    .min(FAR);
                self.0.base + span
            }
        }
    }

    /// Waits until `deadline`: sleeps the host's clock, or advances the
    /// emulated one by the cycles the wait would take. A deadline already
    /// past is no wait.
    pub fn sleep_until(&self, deadline: Instant) {
        let now = self.now();
        if deadline <= now {
            return;
        }
        match self.hz() {
            None => std::thread::sleep(deadline - now),
            Some(hz) => {
                // Rounded up, so that the clock has reached the deadline
                // afterwards and `now() >= deadline` holds.
                let cycles = ((deadline - now).as_secs_f64() * hz).ceil() as u64;
                let cycles = cycles.max(1);
                // A saturating add (the std `fetch_update` is being renamed).
                let idle = &self.0.idle_cycles;
                let mut seen = idle.load(Ordering::Relaxed);
                while let Err(now) = idle.compare_exchange_weak(
                    seen,
                    seen.saturating_add(cycles),
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    seen = now;
                }
            }
        }
    }
}

impl Default for RunClock {
    fn default() -> Self {
        Self::host()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_host_clock_is_the_hosts() {
        let clock = RunClock::host();
        assert!(!clock.is_emulated());
        let before = Instant::now();
        let now = clock.now();
        assert!(now >= before && now <= Instant::now());
    }

    #[test]
    fn emulated_time_follows_published_cycles() {
        let clock = RunClock::host();
        clock.set_hz(Some(1_000_000.0));
        let start = clock.now();
        clock.publish_cycles(500_000);
        assert_eq!(clock.now() - start, Duration::from_millis(500));
        clock.publish_cycles(2_500_000);
        assert_eq!(clock.now() - start, Duration::from_millis(2500));
    }

    #[test]
    fn sleeping_advances_emulated_time_without_waiting_and_counts_as_idle_cycles() {
        let clock = RunClock::host();
        clock.set_hz(Some(25_000_000.0));
        let start = clock.now();
        let wall = Instant::now();
        clock.sleep_until(start + Duration::from_secs(3600));
        assert!(wall.elapsed() < Duration::from_secs(5), "must not sleep");
        let now = clock.now();
        assert!(
            now >= start + Duration::from_secs(3600),
            "reaches the deadline"
        );
        assert!(
            now < start + Duration::from_millis(3_600_001),
            "and not far past it"
        );
        let idle = clock.idle_cycles();
        assert!((idle as f64 - 3600.0 * 25_000_000.0).abs() < 2.0, "{idle}");
        // A deadline already past is no wait.
        clock.sleep_until(start);
        assert_eq!(clock.idle_cycles(), idle);
    }

    #[test]
    fn a_wait_of_years_saturates_instead_of_overflowing() {
        let clock = RunClock::host();
        clock.set_hz(Some(25_000_000.0));
        let start = clock.now();
        // About 136 years: more than the clock is allowed to reach.
        clock.sleep_until(start + Duration::from_secs(u64::from(u32::MAX) * 2));
        clock.sleep_until(start + Duration::from_secs(u64::from(u32::MAX) * 2));
        assert!(clock.now() > start + Duration::from_secs(365 * 24 * 3600));
        assert!(clock.idle_cycles() > 0);
    }

    #[test]
    fn host_sleeping_really_waits() {
        let clock = RunClock::host();
        let started = Instant::now();
        clock.sleep_until(started + Duration::from_millis(30));
        assert!(started.elapsed() >= Duration::from_millis(30));
    }

    #[test]
    fn the_clock_can_be_switched_back_to_the_host() {
        let clock = RunClock::host();
        clock.set_hz(Some(1_000_000.0));
        assert_eq!(clock.hz(), Some(1_000_000.0));
        clock.set_hz(None);
        assert!(!clock.is_emulated());
        clock.set_hz(Some(0.0));
        assert!(!clock.is_emulated(), "a zero rate is no rate");
    }
}
