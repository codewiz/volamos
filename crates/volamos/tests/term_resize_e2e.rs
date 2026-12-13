//! A resized host terminal reported to the guest (issue #488), against the
//! actual `volamos` binary on a pseudo-terminal, driven with
//! `fixtures/rawresize` (`fixtures/gen_rawresize.py`): a guest that
//! switches its input to raw, asks the console for window-resize events
//! (`CSI 12 {`), and blocks in `Read()`.
//!
//! What this pins that the unit tests in `volamos_core::hostterm` and
//! `termout` cannot: that a host `SIGWINCH` wakes a read that is already
//! blocked (a signal alone would not end it), that what it gets is the
//! console's class 12 report, and that a guest that did not ask is not
//! told.
//!
//! Unix-only: pseudo-terminals and signals are POSIX. A `libc`
//! dev-dependency opens the pty and sends the signal.

#![cfg(unix)]

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const RAWRESIZE_PATH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/rawresize");
const RAWRESIZELATE_PATH: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/rawresizelate");
const RAWTEST_PATH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/rawtest");

/// Long enough for a slow CI runner to start the binary, short enough
/// that a hang fails the test instead of the job.
const LIMIT: Duration = Duration::from_secs(30);

struct Pty {
    master: OwnedFd,
    slave: OwnedFd,
}

fn open_pty() -> Pty {
    unsafe {
        let master = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
        assert!(master >= 0, "posix_openpt");
        assert_eq!(libc::grantpt(master), 0);
        assert_eq!(libc::unlockpt(master), 0);
        let name = libc::ptsname(master);
        assert!(!name.is_null());
        let slave = libc::open(name, libc::O_RDWR | libc::O_NOCTTY);
        assert!(slave >= 0, "open the pty slave");
        Pty {
            master: OwnedFd::from_raw_fd(master),
            slave: OwnedFd::from_raw_fd(slave),
        }
    }
}

impl Pty {
    fn write(&self, bytes: &[u8]) {
        let n = unsafe { libc::write(self.master.as_raw_fd(), bytes.as_ptr().cast(), bytes.len()) };
        assert_eq!(n, bytes.len() as isize);
    }

    /// Reads from the master until `marker` has appeared, or fails.
    fn read_until(&self, marker: &str) -> String {
        let mut seen = Vec::new();
        let deadline = Instant::now() + LIMIT;
        while Instant::now() < deadline {
            let mut pollfd = libc::pollfd {
                fd: self.master.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            if unsafe { libc::poll(&mut pollfd, 1, 200) } <= 0 {
                continue;
            }
            let mut buf = [0u8; 256];
            let n =
                unsafe { libc::read(self.master.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
            seen.extend_from_slice(&buf[..n as usize]);
            if String::from_utf8_lossy(&seen).contains(marker) {
                return String::from_utf8_lossy(&seen).into_owned();
            }
        }
        panic!(
            "never saw {marker:?}; got {:?}",
            String::from_utf8_lossy(&seen)
        );
    }

    fn spawn(&self, program: &str) -> Child {
        let stdio = || Stdio::from(self.slave.try_clone().expect("dup the slave"));
        Command::new(env!("CARGO_BIN_EXE_volamos"))
            .env("LC_ALL", "en_US.UTF-8")
            .arg(program)
            .stdin(stdio())
            .stdout(stdio())
            .stderr(stdio())
            .spawn()
            .expect("failed to spawn the volamos binary")
    }
}

fn wait_for_exit(child: &mut Child) -> std::process::ExitStatus {
    let deadline = Instant::now() + LIMIT;
    loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            return status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("volamos did not exit");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The host terminal being resized, as far as the process can tell.
fn send_winch(child: &Child) {
    assert_eq!(
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGWINCH) },
        0
    );
}

#[test]
fn a_resize_wakes_a_blocked_read_with_the_class_12_report_488() {
    let pty = open_pty();
    let mut child = pty.spawn(RAWRESIZE_PATH);
    // READY comes after `CSI 12 {`: the guest is raw and class 12 is set,
    // and is (or is about to be) blocked in `Read()`.
    pty.read_until("READY");
    send_winch(&child);
    // The guest checks the 18 bytes it read are the console's report.
    pty.read_until("RESIZED");
    let status = wait_for_exit(&mut child);
    assert_eq!(status.code(), Some(0), "the report was not the console's");
}

#[test]
fn a_resize_that_arrives_before_the_guest_reads_is_still_reported_488() {
    let pty = open_pty();
    let mut child = pty.spawn(RAWRESIZELATE_PATH);
    // The guest waits half a second after READY before it reads, so the
    // signal lands while it is not waiting for input: the resize is found
    // pending when it calls `Read()`, and reported at once.
    pty.read_until("READY");
    send_winch(&child);
    pty.read_until("RESIZED");
    let status = wait_for_exit(&mut child);
    assert_eq!(status.code(), Some(0), "the report was not the console's");
}

#[test]
fn a_resize_is_not_reported_to_a_guest_that_did_not_ask_488() {
    let pty = open_pty();
    let mut child = pty.spawn(RAWTEST_PATH);
    // `rawtest` goes raw and reads one byte, but never sets class 12.
    pty.read_until("READY");
    send_winch(&child);
    // Had the resize been reported, its first byte (0x9B) would end the
    // read. Give it the time it would need, then type a key.
    std::thread::sleep(Duration::from_millis(300));
    pty.write(b"x");
    let status = wait_for_exit(&mut child);
    assert_eq!(
        status.code(),
        Some(i32::from(b'x')),
        "the key, not a report"
    );
}
