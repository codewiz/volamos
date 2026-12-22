//! The host terminal behind `Input()`: `SetMode` raw/cooked and
//! `WaitForChar` (issue #315).
//!
//! `Input()` and `Output()` are backed directly by host stdin/stdout, not
//! by a console handler, so there is no handler to send
//! `ACTION_SCREEN_MODE` to. When stdin is a TTY this module does what the
//! console handler does for it instead: `SetMode(fh, 1)` puts the host
//! terminal in raw mode and `SetMode(fh, 0)` puts it back, and
//! `WaitForChar` asks the terminal whether a key is waiting. When stdin is
//! not a TTY (a pipe, a file, CI, the comparison harnesses) nothing here
//! does anything and every caller behaves as it did before.
//!
//! # What "raw" means
//!
//! The console documentation (the AmigaDOS Manual's console-handler
//! chapter, and the `SetMode` autodoc: 1 = `RAW:`, 0 = `CON:`) says that
//! in raw mode "the console reports every keystroke individually to its
//! clients, without interpreting them", does not echo, and satisfies a
//! pending read for every single keystroke. The one exception is
//! `Ctrl+C` to `Ctrl+F`, "always interpreted" as break signals, and
//! `Ctrl+\` does not make an EOF condition but arrives as the byte `0x1c`.
//! The host equivalent, applied to a copy of the settings saved at the
//! first switch:
//!
//! - `ICANON` and `ECHO` (with its variants) off, `VMIN` 1 and `VTIME` 0:
//!   a read returns as soon as one key has arrived, and nothing is echoed.
//! - `ICRNL`/`INLCR`/`IGNCR` off: Return arrives as `CR` (`0x0d`), as the
//!   Amiga keyboard sends it, not as the host's `LF`.
//! - `IXON`/`IXOFF` off, `IEXTEN` off: `Ctrl+S`, `Ctrl+Q`, `Ctrl+V`, ...
//!   arrive as bytes.
//! - `ISIG` **stays on**, so `Ctrl+C` is still the host `SIGINT` that
//!   [`crate::exectask`] turns into `SIGBREAKF_CTRL_C`, and a runaway
//!   guest can still be interrupted. As ever, the break reaches the guest
//!   at its next library call: one blocked in `Read` sees it when the
//!   read returns, and only a second `Ctrl+C`, which forces the exit,
//!   stops it before that. `VQUIT` and `VSUSP` (and `VDSUSP`
//!   where it exists) are disabled instead, so `Ctrl+\` and `Ctrl+Z`
//!   arrive as bytes, as they do from the Amiga console. `Ctrl+D`,
//!   `Ctrl+E` and `Ctrl+F` do not arrive at all: as on the real console
//!   they are taken out of the input and raised as `SIGBREAKF_CTRL_D`,
//!   `SIGBREAKF_CTRL_E` and `SIGBREAKF_CTRL_F` ([`strip_console_breaks`]).
//!   A guest that wants `Ctrl+D` as a key (an end-of-input convention) has
//!   to watch for the signal instead, as it would on an Amiga.
//! - Output processing (`OPOST`) is left alone, so a guest's `LF` still
//!   moves to the start of the next line.
//!
//! `SetMode(fh, 0)` restores the settings saved at the first switch.
//! (`SetMode(fh, 2)`, the V47 medium mode, is treated as cooked.) A guest
//! that talks to the console by hand gets the same through
//! `ACTION_SCREEN_MODE` and `ACTION_WAIT_CHAR` packets
//! (`crate::dospkt`): there is one console, the host's, so a packet acts
//! on that one whichever handle's port it was sent to.
//!
//! # Leaving the terminal as it was
//!
//! A failed run must never leave the user's terminal raw. The original
//! settings are put back on every way out of the process:
//!
//! - an ordinary exit, `process::exit`, and a panic that reaches `main`:
//!   an `atexit` hook, registered at the first switch to raw;
//! - a host `SIGTERM` or a second `SIGINT`: the forced-exit thread in
//!   [`crate::exectask`] calls [`restore_stdin_mode`] before it `_exit`s.
//!
//! The one path that does not is a forced exit when that thread could not
//! be started (the signal handler then calls `_exit` directly); there the
//! terminal stays raw and `stty sane` is the way out.
//!
//! # Reading
//!
//! When stdin is a TTY its reads bypass `std`'s stdin buffer
//! ([`read_stdin`]): `WaitForChar` asks the kernel whether input is
//! waiting, which would not see bytes `std` had already pulled into its
//! own buffer. Non-TTY stdin keeps `std`'s buffered reads, which matter
//! for a piped guest reading it a byte at a time.
//!
//! # Translation
//!
//! Every byte read from the terminal, by a guest read or by the
//! break-key pump, goes through one [`crate::termin::TermInput`]
//! before it reaches [`LOOKAHEAD`](unix): host keys become Amiga key
//! sequences in raw mode, and UTF-8 becomes Latin-1, as the CLI's
//! `--term-escapes`/`--term-charset` say ([`set_input_translation`]).
//! A key sequence or character cut off at the end of a read is held;
//! if nothing more arrives within [`HELD_INPUT_WAIT`] it is let go (a
//! lone `ESC` is the Esc key). With both settings off the translator
//! passes every byte through, and reads behave as they did before.
//!
//! The console's answers to the guest's own requests are put into the
//! same queue ([`inject_console_input`]): the window bounds report, which
//! volamos makes from the terminal's size ([`terminal_size`]), and the
//! cursor position report, which the terminal sends itself.
//!
//! A piped stdin is read through `std`'s buffer as before, and only
//! translated when `--term-charset on` asks for it ([`read_piped_stdin`]).
//!
//! # Raw input events: a resized terminal (issue #488)
//!
//! A full-screen program asks the console to report window events with
//! `CSI n {` (aSRE) and stops with `CSI n }` (aRRE); the output filter
//! keeps the classes asked for ([`crate::termout::TermFilter::
//! raw_event_classes`]) and the CLI hands them to [`set_raw_event_classes`].
//! Of the classes only 12 (`IECLASS_SIZEWINDOW`) is made here: when the host
//! terminal is resized (`SIGWINCH`) and the guest has class 12 set, with
//! the console raw and stdin a terminal, the console's report goes into the
//! input ([`SIZE_WINDOW_REPORT`]). The guest then asks for the window
//! bounds again (`CSI 0 SP q`), which is answered from the terminal's new
//! size ([`answer_window_status`]), as it would be on an Amiga.
//!
//! The report is what real Kickstart 3.1 (40.68) and 3.2 give for a window
//! the program resizes, read off the console in Copperline: `CSI
//! 12;0;0;0;x;y;0;0|`, with qualifiers 0, the time as 0;0, and an *x* and
//! *y* that mean nothing (different junk on each ROM, so 0 here).
//!
//! Waking a guest that is blocked in `Read()`, `WaitForChar()` or a `Wait`
//! for a break key is the part that needs care, because a read in progress
//! is not interrupted by a signal (it is retried). The `SIGWINCH` handler
//! sets a flag and also writes a byte to a pipe, and those calls wait on
//! stdin and the pipe together ([`unix`]'s `resize_read_fd`) -- only once
//! class 12 has been set, so a run that never asks is exactly as before.
//! A resize the guest is not waiting for yet is found by the check every
//! library call makes ([`pump_console_breaks_now`]); the pipe is what a
//! signal in the gap between that check and the wait is not lost to.
//!
//! # Other platforms
//!
//! There is no termios outside Unix. Elsewhere stdin is never a TTY as
//! far as this module is concerned, so `SetMode` and `WaitForChar` keep
//! their old answers.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

use crate::termin::{KeyMap, TermInput};

/// How long a key sequence or character cut off at the end of a read is
/// held for the rest, before it is let go. A terminal sends one key's
/// bytes in a single burst, so this only matters for the Esc key itself.
pub(crate) const HELD_INPUT_WAIT: Duration = Duration::from_millis(50);

/// The translation input from the host goes through; see the module
/// docs. `None` until [`set_input_translation`] runs: nothing changes.
static INPUT: Mutex<Option<TermInput>> = Mutex::new(None);

/// Whether [`INPUT`] changes anything, without taking its lock.
static INPUT_ACTIVE: AtomicBool = AtomicBool::new(false);

fn with_input<R>(f: impl FnOnce(&mut TermInput) -> R) -> R {
    let mut input = INPUT.lock().unwrap_or_else(|e| e.into_inner());
    f(input.get_or_insert_with(|| TermInput::new(false, false, KeyMap::default())))
}

/// Sets how host input is translated for the guest (issue #426): `keys`
/// translates key sequences in raw mode, `charset` converts UTF-8 to
/// Latin-1, `map` is the key mapping. For the CLI, once, before the run.
pub fn set_input_translation(keys: bool, charset: bool, map: KeyMap) {
    let input = TermInput::new(keys, charset, map);
    INPUT_ACTIVE.store(input.is_active(), Ordering::Relaxed);
    *INPUT.lock().unwrap_or_else(|e| e.into_inner()) = Some(input);
}

/// Whether host input is translated at all.
pub(crate) fn input_translates() -> bool {
    INPUT_ACTIVE.load(Ordering::Relaxed)
}

/// `bytes`, just read from the host, translated onto the end of `ahead`.
fn ingest(bytes: &[u8], raw: bool, ahead: &mut std::collections::VecDeque<u8>) {
    let mut out = Vec::with_capacity(bytes.len());
    with_input(|t| t.feed(bytes, raw, &mut out));
    ahead.extend(out);
}

/// Lets go of held input onto the end of `ahead`.
fn flush_input(ahead: &mut std::collections::VecDeque<u8>) {
    let mut out = Vec::new();
    with_input(|t| t.flush(&mut out));
    ahead.extend(out);
}

/// How much longer held input waits before it is let go: `None` when
/// nothing is held, zero when it has waited long enough.
fn held_input_wait() -> Option<Duration> {
    with_input(|t| t.held_for()).map(|held| HELD_INPUT_WAIT.saturating_sub(held))
}

/// Whether a cursor position request the guest sends can be answered: the
/// terminal's answer arrives on stdin, so it has to be a terminal, in raw
/// mode (a cooked read would hold the answer until Return), with key
/// translation on to turn the answer into the Amiga's form.
pub fn cursor_reports_readable() -> bool {
    stdin_is_tty() && stdin_is_raw() && with_input(|t| t.translates_keys())
}

/// The guest asked for the cursor position and the request went to the
/// terminal: read its answer as one.
pub fn expect_cursor_report() {
    with_input(|t| t.expect_cursor_report());
}

/// Answers the guest's window status request (`CSI SP q`) with the
/// window bounds report the RKRM Devices console chapter gives ("for a
/// window that holds 20 lines with 60 characters per line ... `9B 31 3B
/// 31 3B 32 30 3B 36 30 20 72`"), from the terminal's size. Nothing when
/// stdin isn't a terminal, or the size can't be had.
pub fn answer_window_status() {
    if !stdin_is_tty() {
        return;
    }
    if let Some((rows, cols)) = terminal_size() {
        inject_console_input(format!("\u{9b}1;1;{rows};{cols} r").as_bytes());
    }
}

/// Bytes for a piped stdin read ahead and already translated: see
/// [`read_piped_stdin`].
static PIPED_AHEAD: Mutex<std::collections::VecDeque<u8>> =
    Mutex::new(std::collections::VecDeque::new());

/// A read of a stdin that isn't a terminal, translated (only the
/// character conversion can apply: keys need raw mode, which needs a
/// terminal). For when [`input_translates`]; otherwise a plain read does.
pub(crate) fn read_piped_stdin(buf: &mut [u8]) -> std::io::Result<usize> {
    use std::io::Read;
    if buf.is_empty() {
        return Ok(0);
    }
    let mut ahead = PIPED_AHEAD.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        if !ahead.is_empty() {
            let n = buf.len().min(ahead.len());
            for (slot, byte) in buf.iter_mut().zip(ahead.drain(..n)) {
                *slot = byte;
            }
            return Ok(n);
        }
        let mut chunk = [0u8; 4096];
        let n = std::io::stdin().read(&mut chunk)?;
        if n == 0 {
            flush_input(&mut ahead);
            if ahead.is_empty() {
                return Ok(0);
            }
        } else {
            ingest(&chunk[..n], false, &mut ahead);
        }
    }
}

/// Whether `SetMode` has the console in raw mode right now.
static RAW: AtomicBool = AtomicBool::new(false);

/// Break signals (`SIGBREAKF_CTRL_D`/`E`/`F`) raised by keys typed in raw
/// mode and not yet delivered: [`crate::exectask::fold_pending_host_break`]
/// takes them, as it does a host `SIGINT`'s `SIGBREAKF_CTRL_C`.
static PENDING_CONSOLE_BREAKS: AtomicU32 = AtomicU32::new(0);

/// Whether the console is in raw mode (`SetMode(fh, 1)`).
pub(crate) fn stdin_is_raw() -> bool {
    RAW.load(Ordering::SeqCst)
}

/// Takes and clears the pending console break signals.
pub(crate) fn take_console_breaks() -> u32 {
    PENDING_CONSOLE_BREAKS.swap(0, Ordering::SeqCst)
}

/// The raw input event classes the guest has asked the console for (`CSI n
/// {`), a bit per class: see [`set_raw_event_classes`].
static RAW_EVENTS: AtomicU32 = AtomicU32::new(0);

/// `IECLASS_SIZEWINDOW`, the raw input event class of a window resized.
pub const RAW_EVENT_SIZE_WINDOW: u32 = 12;

/// The console's input event report for a resized window (aIER, class 12):
/// `CSI 12;0;0;<qualifiers>;<x>;<y>;<seconds>;<microseconds>|`, as Kickstart
/// 3.1 and 3.2 send it, with every field but the class 0.
pub(crate) const SIZE_WINDOW_REPORT: &[u8] = b"\x9b12;0;0;0;0;0;0;0|";

/// Tells the input side which raw input event classes the guest has set,
/// a bit per class: the output filter's view of `CSI n {` and `CSI n }`.
/// Setting class 12 starts watching the terminal's size ([`SIZE_WINDOW_
/// REPORT`]); nothing else is made yet. Called after each write.
pub fn set_raw_event_classes(classes: u32) {
    let before = RAW_EVENTS.swap(classes, Ordering::SeqCst);
    let size = 1 << RAW_EVENT_SIZE_WINDOW;
    #[cfg(unix)]
    if classes & size != 0 && before & size == 0 && stdin_is_tty() {
        // A resize from before the guest asked is not news to it.
        unix::forget_pending_resize();
        unix::start_resize_notifier();
    }
    #[cfg(not(unix))]
    let _ = (before, size);
}

/// Whether a resize is reported to the guest: it asked for class 12, the
/// console is raw (a cooked console is line input, with no events), and
/// stdin is a terminal.
fn size_window_report_due(classes: u32, tty: bool, raw: bool) -> bool {
    tty && raw && classes & (1 << RAW_EVENT_SIZE_WINDOW) != 0
}

/// Removes `Ctrl+D`, `Ctrl+E` and `Ctrl+F` from raw-mode input and raises
/// the break signals they stand for instead, as the console does ("the
/// keystrokes `Ctrl+C` to `Ctrl+F` are always interpreted and send break
/// signals instead of their ASCII codes" -- `Ctrl+C` is the host `SIGINT`
/// here). Compacts `buf` and returns how many bytes are left.
pub(crate) fn strip_console_breaks(buf: &mut [u8]) -> usize {
    let (kept, raised) = strip_breaks(buf);
    if raised != 0 {
        PENDING_CONSOLE_BREAKS.fetch_or(raised, Ordering::SeqCst);
    }
    kept
}

/// [`strip_console_breaks`] without the side effect: the bytes kept and
/// the break signals the removed ones stand for.
fn strip_breaks(buf: &mut [u8]) -> (usize, u32) {
    use crate::exectask::{SIGBREAKF_CTRL_D, SIGBREAKF_CTRL_E, SIGBREAKF_CTRL_F};
    let mut raised = 0;
    let mut kept = 0;
    for i in 0..buf.len() {
        let byte = buf[i];
        match byte {
            0x04 => raised |= SIGBREAKF_CTRL_D,
            0x05 => raised |= SIGBREAKF_CTRL_E,
            0x06 => raised |= SIGBREAKF_CTRL_F,
            _ => {
                buf[kept] = byte;
                kept += 1;
            }
        }
    }
    (kept, raised)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exectask::{SIGBREAKF_CTRL_D, SIGBREAKF_CTRL_E, SIGBREAKF_CTRL_F};

    #[test]
    fn ctrl_d_e_f_become_break_signals_and_leave_the_input_315() {
        let mut buf = *b"a\x04b\x05\x06c";
        let (kept, raised) = strip_breaks(&mut buf);
        assert_eq!(&buf[..kept], b"abc");
        assert_eq!(
            raised,
            SIGBREAKF_CTRL_D | SIGBREAKF_CTRL_E | SIGBREAKF_CTRL_F
        );
    }

    #[test]
    fn input_without_those_keys_is_untouched_315() {
        // Ctrl-C (0x03) never arrives as a byte (ISIG); Ctrl-\ and Ctrl-Z
        // (0x1c, 0x1a) are ordinary raw input, and so is CR.
        let mut buf = *b"\x03\x1c\x1a\rx";
        let (kept, raised) = strip_breaks(&mut buf);
        assert_eq!((kept, raised), (5, 0));
        assert_eq!(&buf, b"\x03\x1c\x1a\rx");
    }

    #[test]
    fn a_read_of_only_break_keys_keeps_nothing_315() {
        let mut buf = [0x04, 0x04];
        assert_eq!(strip_breaks(&mut buf), (0, SIGBREAKF_CTRL_D));
    }
}

#[cfg(unix)]
pub use unix::restore_stdin_mode;
#[cfg(unix)]
pub use unix::{inject_console_input, terminal_size};
#[cfg(unix)]
pub(crate) use unix::{
    pump_console_breaks, pump_console_breaks_now, read_stdin, set_stdin_raw, stdin_has_key,
    stdin_is_tty, stdio_is_console, wait_for_console_input_until,
};

#[cfg(not(unix))]
mod fallback {
    use super::Duration;

    /// Nothing to restore: no terminal mode is ever changed here.
    pub fn restore_stdin_mode() {}
    pub(crate) fn stdin_is_tty() -> bool {
        false
    }
    pub(crate) fn stdio_is_console(_stdout: bool) -> bool {
        false
    }
    pub(crate) fn set_stdin_raw(_raw: bool) -> Result<(), i32> {
        Ok(())
    }
    pub(crate) fn stdin_has_key(_timeout: Duration) -> bool {
        false
    }
    pub(crate) fn pump_console_breaks() {}
    pub(crate) fn pump_console_breaks_now() {}
    pub(crate) fn wait_for_console_input_until(_deadline: Option<std::time::Instant>) -> bool {
        false
    }
    pub(crate) fn read_stdin(_buf: &mut [u8]) -> std::io::Result<usize> {
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }
    /// Nowhere to put it: stdin is never a terminal here.
    pub fn inject_console_input(_bytes: &[u8]) {}
    pub fn terminal_size() -> Option<(u16, u16)> {
        None
    }
}
#[cfg(not(unix))]
pub use fallback::{inject_console_input, restore_stdin_mode, terminal_size};
#[cfg(not(unix))]
pub(crate) use fallback::{
    pump_console_breaks, pump_console_breaks_now, read_stdin, set_stdin_raw, stdin_has_key,
    stdin_is_tty, stdio_is_console, wait_for_console_input_until,
};

#[cfg(unix)]
mod unix {
    use super::Duration;
    use std::sync::Mutex;

    /// A terminal's saved settings, and whether it is currently raw.
    pub(super) struct Term {
        fd: i32,
        saved: Option<libc::termios>,
    }

    impl Term {
        pub(super) const fn new(fd: i32) -> Self {
            Self { fd, saved: None }
        }

        /// Saves the current settings (the first time only) and applies
        /// raw or the saved settings. `Err` is an `errno`.
        pub(super) fn set_raw(&mut self, raw: bool) -> Result<(), i32> {
            let saved = match self.saved {
                Some(saved) => saved,
                None => {
                    // SAFETY: an all-zero termios is a valid out-parameter.
                    let mut current: libc::termios = unsafe { std::mem::zeroed() };
                    if unsafe { libc::tcgetattr(self.fd, &mut current) } != 0 {
                        return Err(last_errno());
                    }
                    self.saved = Some(current);
                    current
                }
            };
            let wanted = if raw { raw_settings(&saved) } else { saved };
            apply(self.fd, &wanted)
        }

        /// Puts back the settings saved by the first [`Self::set_raw`], if
        /// there were any.
        pub(super) fn restore(&self) {
            if let Some(saved) = &self.saved {
                let _ = apply(self.fd, saved);
            }
        }
    }

    /// `tcsetattr(fd, TCSANOW, settings)`, which is what a switch needs to
    /// be to run under [`STDIN_TERM`]'s lock and in the forced-exit thread:
    ///
    /// - `TCSANOW`, not `TCSADRAIN`: draining waits for queued output, and
    ///   a terminal whose output is stalled (`Ctrl+S`, a hung ssh session)
    ///   would hold the lock -- and so a forced exit -- up behind it. The
    ///   flags raw mode changes do not touch output.
    /// - `SIGTTOU` blocked meanwhile, as shells do: from a background
    ///   process group the call would stop the whole process, the `atexit`
    ///   restore included.
    /// - Retried after a signal.
    fn apply(fd: i32, settings: &libc::termios) -> Result<(), i32> {
        // `SIGTTOU` blocked for this thread only (`pthread_sigmask`, not
        // `signal`: that would change the disposition for every thread, and
        // race with the others doing the same). A blocked `SIGTTOU` lets
        // the call through from a background process group.
        let mut block: libc::sigset_t = unsafe { std::mem::zeroed() };
        let mut previous: libc::sigset_t = unsafe { std::mem::zeroed() };
        unsafe {
            libc::sigemptyset(&mut block);
            libc::sigaddset(&mut block, libc::SIGTTOU);
            libc::pthread_sigmask(libc::SIG_BLOCK, &block, &mut previous);
        }
        let result = loop {
            if unsafe { libc::tcsetattr(fd, libc::TCSANOW, settings) } == 0 {
                break Ok(());
            }
            let errno = last_errno();
            if errno != libc::EINTR {
                break Err(errno);
            }
        };
        unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, &previous, std::ptr::null_mut()) };
        result
    }

    fn last_errno() -> i32 {
        std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
    }

    /// `saved` with the raw-mode changes the module docs list.
    pub(super) fn raw_settings(saved: &libc::termios) -> libc::termios {
        let mut t = *saved;
        t.c_lflag &=
            !(libc::ICANON | libc::ECHO | libc::ECHOE | libc::ECHOK | libc::ECHONL | libc::IEXTEN);
        t.c_iflag &= !(libc::ICRNL | libc::INLCR | libc::IGNCR | libc::IXON | libc::IXOFF);
        t.c_cc[libc::VMIN] = 1;
        t.c_cc[libc::VTIME] = 0;
        t.c_cc[libc::VQUIT] = libc::_POSIX_VDISABLE;
        t.c_cc[libc::VSUSP] = libc::_POSIX_VDISABLE;
        #[cfg(target_vendor = "apple")]
        {
            t.c_cc[libc::VDSUSP] = libc::_POSIX_VDISABLE;
        }
        t
    }

    /// Stdin's terminal. Locked from the guest's thread and, at exit,
    /// from whichever thread exits.
    static STDIN_TERM: Mutex<Term> = Mutex::new(Term::new(libc::STDIN_FILENO));

    /// Whether stdin is a terminal. Constant for the life of the process.
    pub(crate) fn stdin_is_tty() -> bool {
        unsafe { libc::isatty(libc::STDIN_FILENO) == 1 }
    }

    /// Whether the console handles can be switched: stdin is a terminal
    /// and, for the `Output()` handle (which doubles as the console `*`),
    /// so is stdout -- a program whose output is redirected to a file has
    /// no console on that handle.
    pub(crate) fn stdio_is_console(stdout: bool) -> bool {
        stdin_is_tty() && (!stdout || unsafe { libc::isatty(libc::STDOUT_FILENO) == 1 })
    }

    /// `SetMode(fh, raw)` on a console handle: raw (`true`) or cooked.
    /// `Ok` and nothing done when stdin is not a terminal. `Err` is an
    /// `errno` from the terminal driver.
    pub(crate) fn set_stdin_raw(raw: bool) -> Result<(), i32> {
        if !stdin_is_tty() {
            return Ok(());
        }
        let mut term = STDIN_TERM.lock().unwrap_or_else(|e| e.into_inner());
        let first = term.saved.is_none();
        term.set_raw(raw)?;
        if super::RAW.swap(raw, std::sync::atomic::Ordering::SeqCst) != raw {
            // A resize while the console was in the other mode is not
            // reported once it changes (issue #488).
            forget_pending_resize();
        }
        if first {
            register_exit_hook();
        }
        Ok(())
    }

    /// Puts stdin's terminal back as it was before the first `SetMode`.
    /// Safe to call any number of times, and when nothing was changed.
    /// Called at exit and by the forced-exit thread; see the module docs.
    pub fn restore_stdin_mode() {
        STDIN_TERM
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .restore();
        super::RAW.store(false, std::sync::atomic::Ordering::SeqCst);
    }

    extern "C" fn restore_at_exit() {
        restore_stdin_mode();
    }

    fn register_exit_hook() {
        static REGISTERED: std::sync::Once = std::sync::Once::new();
        REGISTERED.call_once(|| {
            unsafe { libc::atexit(restore_at_exit) };
        });
    }

    /// `timeout` in whole milliseconds for `poll(2)`, rounded up: a 100 us
    /// wait must not become a 0 ms poll that never waits.
    pub(super) fn poll_millis(timeout: Duration) -> i32 {
        timeout.as_micros().div_ceil(1_000).min(i32::MAX as u128) as i32
    }

    /// Whether `fd` has input to read within `timeout`.
    pub(super) fn fd_ready(fd: i32, timeout: Duration) -> bool {
        let mut pollfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let millis = poll_millis(timeout);
        loop {
            let n = unsafe { libc::poll(&mut pollfd, 1, millis) };
            if n >= 0 {
                // POLLHUP/POLLERR also mean a read would not block.
                return n > 0;
            }
            if last_errno() != libc::EINTR {
                return false;
            }
        }
    }

    /// Whether a key is waiting on stdin, or arrives within `timeout`.
    pub(crate) fn stdin_ready(timeout: Duration) -> bool {
        fd_ready(libc::STDIN_FILENO, timeout)
    }

    /// One `read(2)` of `fd`, retried after a signal.
    pub(super) fn read_fd(fd: i32, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n >= 0 {
                return Ok(n as usize);
            }
            let err = std::io::Error::last_os_error();
            if err.kind() != std::io::ErrorKind::Interrupted {
                return Err(err);
            }
        }
    }

    /// A resize of the host terminal has been seen and not yet turned into
    /// the console's report ([`take_resize`]).
    static RESIZE_PENDING: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);
    /// The pipe the `SIGWINCH` handler writes to, so that a call waiting on
    /// stdin can also wait for a resize: its read end, and write end, or -1
    /// before [`start_resize_notifier`] has made it.
    static RESIZE_READ: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);
    static RESIZE_WRITE: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

    /// The `SIGWINCH` handler. Only async-signal-safe things: atomics and
    /// `write(2)` on a non-blocking pipe (a full pipe already says a resize
    /// is waiting, so a failed write loses nothing).
    extern "C" fn on_winch(_signum: i32) {
        RESIZE_PENDING.store(true, std::sync::atomic::Ordering::SeqCst);
        let fd = RESIZE_WRITE.load(std::sync::atomic::Ordering::SeqCst);
        if fd >= 0 {
            let byte = 1u8;
            // SAFETY: a valid pointer and length; write(2) is signal-safe.
            let _ = unsafe { libc::write(fd, (&byte as *const u8).cast(), 1) };
        }
    }

    /// Makes the pipe and installs the `SIGWINCH` handler, once; called when
    /// the guest first sets class 12. Best effort: with no pipe or handler
    /// the guest simply gets no resize reports. The pipe is not inherited
    /// by `popen`/`System` children.
    pub(super) fn start_resize_notifier() {
        static STARTED: std::sync::Once = std::sync::Once::new();
        STARTED.call_once(|| {
            if let Err(error) = install_resize_notifier() {
                // Not fatal (the guest just gets no resize reports), but not
                // silent either.
                eprintln!("volamos: cannot watch the terminal size: {error}");
            }
        });
    }

    /// The work of [`start_resize_notifier`]. Nothing is left installed if a
    /// step fails: the handler writes to a pipe that is not non-blocking
    /// only if every `fcntl` worked.
    fn install_resize_notifier() -> std::io::Result<()> {
        let mut fds = [0i32; 2];
        // SAFETY: `fds` holds the two descriptors pipe(2) fills in.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let prepare = |fd: i32| -> std::io::Result<()> {
            // SAFETY: fcntl(2) on a descriptor this function just made.
            unsafe {
                if libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                let flags = libc::fcntl(fd, libc::F_GETFL);
                if flags < 0 || libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(())
        };
        if let Err(error) = prepare(fds[0]).and_then(|()| prepare(fds[1])) {
            // SAFETY: closing the two descriptors made above.
            unsafe {
                libc::close(fds[0]);
                libc::close(fds[1]);
            }
            return Err(error);
        }
        RESIZE_READ.store(fds[0], std::sync::atomic::Ordering::SeqCst);
        RESIZE_WRITE.store(fds[1], std::sync::atomic::Ordering::SeqCst);
        // SAFETY: an all-zero sigaction is a valid starting point; the
        // handler touches nothing but atomics and write(2).
        let installed = unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_winch as extern "C" fn(i32) as libc::sighandler_t;
            action.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(libc::SIGWINCH, &action, std::ptr::null_mut())
        };
        if installed != 0 {
            let error = std::io::Error::last_os_error();
            // The handler never runs, so the pipe is not waited on.
            RESIZE_READ.store(-1, std::sync::atomic::Ordering::SeqCst);
            RESIZE_WRITE.store(-1, std::sync::atomic::Ordering::SeqCst);
            // SAFETY: closing the two descriptors made above.
            unsafe {
                libc::close(fds[0]);
                libc::close(fds[1]);
            }
            return Err(error);
        }
        Ok(())
    }

    /// The read end of the resize pipe, once there is one.
    fn resize_read_fd() -> Option<i32> {
        let fd = RESIZE_READ.load(std::sync::atomic::Ordering::SeqCst);
        (fd >= 0).then_some(fd)
    }

    /// Drops a resize that has been seen and not reported, and the wake it
    /// left on the pipe: one from before the guest asked for the event, or
    /// while the console was cooked, is not news to it.
    pub(super) fn forget_pending_resize() {
        if let Some(fd) = resize_read_fd() {
            drain_fd(fd);
        }
        RESIZE_PENDING.store(false, std::sync::atomic::Ordering::SeqCst);
    }

    /// Whether a resize has been seen and not yet reported.
    #[cfg(test)]
    pub(super) fn resize_pending() -> bool {
        RESIZE_PENDING.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// For a test: stands in a pipe for the resize pipe.
    #[cfg(test)]
    pub(super) fn set_resize_pipe_for_test(read: i32, write: i32) {
        RESIZE_READ.store(read, std::sync::atomic::Ordering::SeqCst);
        RESIZE_WRITE.store(write, std::sync::atomic::Ordering::SeqCst);
    }

    /// For a test: what the handler does to the flag.
    #[cfg(test)]
    pub(super) fn mark_resize_pending_for_test() {
        RESIZE_PENDING.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Reads out whatever `fd` (non-blocking) holds, so that it stops waking
    /// `poll(2)`.
    pub(super) fn drain_fd(fd: i32) {
        let mut buf = [0u8; 64];
        loop {
            // SAFETY: a valid buffer and length.
            let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
        }
    }

    /// Turns a resize the host terminal has had into the console's report on
    /// the end of `ahead`, if the guest wants it ([`super::
    /// size_window_report_due`]). Empties the pipe either way, so the wake
    /// it caused is over. `true` if a report was added.
    pub(super) fn take_resize(ahead: &mut std::collections::VecDeque<u8>) -> bool {
        if let Some(fd) = resize_read_fd() {
            drain_fd(fd);
        }
        if !RESIZE_PENDING.swap(false, std::sync::atomic::Ordering::SeqCst) {
            return false;
        }
        let due = super::size_window_report_due(
            super::RAW_EVENTS.load(std::sync::atomic::Ordering::SeqCst),
            stdin_is_tty(),
            super::stdin_is_raw(),
        );
        if due {
            ahead.extend(super::SIZE_WINDOW_REPORT);
        }
        due
    }

    /// Waits for input on `key_fd` or `resize_fd`, up to `timeout` (`None`:
    /// for ever, or until a signal): `(key_fd's poll events, a resize is
    /// waiting)`. No events and `false` on a timeout or a signal.
    pub(super) fn poll_key_or_resize(
        key_fd: i32,
        resize_fd: i32,
        timeout: Option<Duration>,
    ) -> (libc::c_short, bool) {
        let mut fds = [
            libc::pollfd {
                fd: key_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: resize_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let millis = timeout.map_or(-1, poll_millis);
        // SAFETY: two valid pollfd entries.
        let n = unsafe { libc::poll(fds.as_mut_ptr(), 2, millis) };
        if n <= 0 {
            return (0, false);
        }
        (fds[0].revents, fds[1].revents & libc::POLLIN != 0)
    }

    /// Whether `revents` of a poll on stdin mean a read would not block:
    /// input, or a hang-up, an error or a closed descriptor, which a read
    /// reports at once rather than the wait going round again.
    pub(super) fn key_ready(revents: libc::c_short) -> bool {
        revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
    }

    /// [`stdin_ready`], but a resize the guest asked to be told of also ends
    /// the wait (with its report on the input, so `true`).
    fn stdin_ready_or_resize(timeout: Duration) -> bool {
        let Some(resize_fd) = resize_read_fd() else {
            return stdin_ready(timeout);
        };
        let (revents, resize) = poll_key_or_resize(libc::STDIN_FILENO, resize_fd, Some(timeout));
        if resize {
            take_resize(&mut lookahead());
        }
        key_ready(revents) || resize
    }

    /// Keys read ahead of the guest while it was not reading, with
    /// `Ctrl+D`/`E`/`F` already taken out: see [`pump_console_breaks`].
    static LOOKAHEAD: Mutex<std::collections::VecDeque<u8>> =
        Mutex::new(std::collections::VecDeque::new());

    fn lookahead() -> std::sync::MutexGuard<'static, std::collections::VecDeque<u8>> {
        LOOKAHEAD.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Reads from stdin without `std`'s buffer; see the module docs. In raw
    /// mode `Ctrl+D`/`E`/`F` are not input but break signals
    /// ([`super::strip_console_breaks`]), so a read that finds only those
    /// goes on waiting for a key; keys [`pump_console_breaks`] already read
    /// ahead come first.
    ///
    /// What is read goes through [`super::ingest`]'s translation into
    /// [`LOOKAHEAD`] and is handed out from there, so a key whose
    /// translation is longer than what was read leaves the rest for the
    /// next read. Input held back at the end of a read (an `ESC` that may
    /// start a key sequence) is let go if nothing follows within
    /// [`super::HELD_INPUT_WAIT`].
    pub(crate) fn read_stdin(buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let mut chunk = [0u8; 4096];
        loop {
            {
                let mut ahead = lookahead();
                if !ahead.is_empty() {
                    let n = buf.len().min(ahead.len());
                    for (slot, byte) in buf.iter_mut().zip(ahead.drain(..n)) {
                        *slot = byte;
                    }
                    return Ok(n);
                }
            }
            if let Some(wait) = super::held_input_wait() {
                let ready = stdin_ready_or_resize(wait);
                if !lookahead().is_empty() {
                    continue; // a resize report arrived meanwhile
                }
                if !ready {
                    super::flush_input(&mut lookahead());
                    continue;
                }
            }
            if let Some(resize_fd) = resize_read_fd() {
                // A read in progress is not interrupted by a signal, so wait
                // for a key and for the resize together (issue #488). A
                // signal that ends the wait early lands here too: look again.
                let (revents, resize) = poll_key_or_resize(libc::STDIN_FILENO, resize_fd, None);
                if resize || RESIZE_PENDING.load(std::sync::atomic::Ordering::SeqCst) {
                    take_resize(&mut lookahead());
                    continue;
                }
                if !key_ready(revents) {
                    continue;
                }
            }
            let n = read_fd(libc::STDIN_FILENO, &mut chunk)?;
            if n == 0 {
                let mut ahead = lookahead();
                super::flush_input(&mut ahead);
                if ahead.is_empty() {
                    return Ok(0);
                }
                continue;
            }
            let raw = super::stdin_is_raw();
            let kept = if raw {
                super::strip_console_breaks(&mut chunk[..n])
            } else {
                n
            };
            super::ingest(&chunk[..kept], raw, &mut lookahead());
        }
    }

    /// Puts `bytes` at the end of the console's input, as the console
    /// does with its reports (see the module docs).
    pub fn inject_console_input(bytes: &[u8]) {
        lookahead().extend(bytes);
    }

    /// The terminal's size as `(rows, columns)`, from `TIOCGWINSZ` on
    /// stdout, or stdin if stdout isn't one; `None` if neither says.
    pub fn terminal_size() -> Option<(u16, u16)> {
        [libc::STDOUT_FILENO, libc::STDIN_FILENO]
            .into_iter()
            .find_map(|fd| {
                // SAFETY: an all-zero winsize is a valid out-parameter.
                let mut size: libc::winsize = unsafe { std::mem::zeroed() };
                let ok = unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut size) } == 0;
                (ok && size.ws_row > 0 && size.ws_col > 0).then_some((size.ws_row, size.ws_col))
            })
    }

    /// In raw mode, reads whatever is waiting on `fd` into `ahead` with
    /// `Ctrl+D`/`E`/`F` taken out, and returns the break signals they
    /// stand for. Never blocks.
    pub(super) fn pump_from(fd: i32, ahead: &mut std::collections::VecDeque<u8>) -> u32 {
        if !fd_ready(fd, Duration::ZERO) {
            return 0;
        }
        let mut buf = [0u8; 256];
        let Ok(n) = read_fd(fd, &mut buf) else {
            return 0;
        };
        let (kept, raised) = super::strip_breaks(&mut buf[..n]);
        super::ingest(&buf[..kept], true, ahead);
        raised
    }

    /// Notices `Ctrl+D`/`E`/`F` typed while the guest is not reading, so a
    /// guest that `Wait`s for the signal gets it (the real console raises
    /// it whatever the guest is doing). Called from
    /// [`crate::exectask::fold_pending_host_break`], i.e. at every library
    /// call; does nothing unless the console is raw, and at most every
    /// [`PUMP_INTERVAL`] (a `poll(2)` per call would cost a busy guest
    /// dearly). The other keys read are kept, in order, for the guest's
    /// next read.
    pub(crate) fn pump_console_breaks() {
        if !super::stdin_is_raw() {
            return;
        }
        static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
        static LAST_NANOS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let now = START
            .get_or_init(std::time::Instant::now)
            .elapsed()
            .as_nanos() as u64;
        let last = LAST_NANOS.load(std::sync::atomic::Ordering::Relaxed);
        if last != 0 && now.saturating_sub(last) < PUMP_INTERVAL.as_nanos() as u64 {
            return;
        }
        LAST_NANOS.store(now.max(1), std::sync::atomic::Ordering::Relaxed);
        pump_console_breaks_now();
    }

    /// How often [`pump_console_breaks`] looks at the terminal.
    const PUMP_INTERVAL: Duration = Duration::from_millis(2);

    /// [`pump_console_breaks`] without the rate limit, for a caller that has
    /// just been told input is waiting (a limited pump could skip it and
    /// spin).
    pub(crate) fn pump_console_breaks_now() {
        if !super::stdin_is_raw() {
            return;
        }
        let raised = pump_from(libc::STDIN_FILENO, &mut lookahead());
        if raised != 0 {
            super::PENDING_CONSOLE_BREAKS.fetch_or(raised, std::sync::atomic::Ordering::SeqCst);
        }
        // A resize the guest is not blocked on a read for: it still finds
        // the report in its input at its next read or `WaitForChar`.
        if RESIZE_PENDING.load(std::sync::atomic::Ordering::SeqCst) {
            take_resize(&mut lookahead());
        }
    }

    /// Blocks until stdin has input, `deadline` passes (`None`: never), or
    /// a signal arrives; the caller then looks again. Polls in short slices
    /// so a host `SIGINT` that landed just before the `poll` is noticed
    /// within one rather than waiting for the next key. `false` if the
    /// terminal has hung up -- it would never block again, so a caller
    /// must not wait on it in a loop. For a `Wait` on a console break key
    /// ([`crate::exectask`]).
    pub(crate) fn wait_for_console_input_until(deadline: Option<std::time::Instant>) -> bool {
        const SLICE: Duration = Duration::from_millis(50);
        let mut pollfd = libc::pollfd {
            fd: libc::STDIN_FILENO,
            events: libc::POLLIN,
            revents: 0,
        };
        let mut slice = SLICE;
        if let Some(deadline) = deadline {
            slice = slice.min(deadline.saturating_duration_since(std::time::Instant::now()));
        }
        // A resize the guest asked to be told of ends the wait too, with its
        // report on the input (issue #488).
        if let Some(resize_fd) = resize_read_fd() {
            let (revents, resize) = poll_key_or_resize(libc::STDIN_FILENO, resize_fd, Some(slice));
            if resize || RESIZE_PENDING.load(std::sync::atomic::Ordering::SeqCst) {
                take_resize(&mut lookahead());
                return true;
            }
            // As below: true unless the terminal has hung up.
            return revents & libc::POLLIN != 0
                || revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) == 0;
        }
        pollfd.revents = 0;
        let n = unsafe { libc::poll(&mut pollfd, 1, poll_millis(slice)) };
        if n < 0 {
            return last_errno() == libc::EINTR;
        }
        pollfd.revents & libc::POLLIN != 0
            || pollfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) == 0
    }

    /// Whether a key can be read from stdin now or arrives within
    /// `timeout`. In raw mode a `Ctrl+D`/`E`/`F` is a break signal, not a
    /// key, so those do not count (and are raised as they are noticed).
    pub(crate) fn stdin_has_key(timeout: Duration) -> bool {
        if !lookahead().is_empty() {
            return true;
        }
        if !super::stdin_is_raw() {
            return stdin_ready(timeout);
        }
        let deadline = std::time::Instant::now() + timeout;
        loop {
            pump_console_breaks_now();
            let held = super::held_input_wait();
            if held == Some(Duration::ZERO) {
                // Held long enough (a lone Esc): it is a key now.
                super::flush_input(&mut lookahead());
            }
            if !lookahead().is_empty() {
                return true;
            }
            let now = std::time::Instant::now();
            if now >= deadline {
                return false;
            }
            // Wake for whichever comes first: input, the end of the
            // timeout, or the held input's moment being up -- never past
            // the caller's timeout, so WaitForChar(fh, 0) doesn't block.
            let wait = held.map_or(deadline - now, |h| h.min(deadline - now));
            if !stdin_ready_or_resize(wait) && held.is_none() {
                return false;
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// A pseudo-terminal: `(master, slave)`.
        fn pty() -> (i32, i32) {
            unsafe {
                let master = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
                assert!(master >= 0, "posix_openpt");
                assert_eq!(libc::grantpt(master), 0);
                assert_eq!(libc::unlockpt(master), 0);
                let name = libc::ptsname(master);
                assert!(!name.is_null());
                let slave = libc::open(name, libc::O_RDWR | libc::O_NOCTTY);
                assert!(slave >= 0, "open slave");
                (master, slave)
            }
        }

        fn attrs(fd: i32) -> libc::termios {
            let mut t: libc::termios = unsafe { std::mem::zeroed() };
            assert_eq!(unsafe { libc::tcgetattr(fd, &mut t) }, 0);
            t
        }

        /// The `c_lflag` bits raw mode changes. Not the whole word: the
        /// kernel keeps bits of its own there (BSD's `NOKERNINFO`) that
        /// read back differently after any `tcsetattr`.
        const LFLAG_BITS: libc::tcflag_t = libc::ICANON
            | libc::ECHO
            | libc::ECHOE
            | libc::ECHOK
            | libc::ECHONL
            | libc::ISIG
            | libc::IEXTEN;

        fn close(fds: &[i32]) {
            for &fd in fds {
                unsafe { libc::close(fd) };
            }
        }

        #[test]
        fn raw_mode_applies_the_documented_settings_and_cooked_restores_them_315() {
            let (master, slave) = pty();
            let original = attrs(slave);
            assert_ne!(original.c_lflag & libc::ICANON, 0, "a pty starts cooked");

            let mut term = Term::new(slave);
            term.set_raw(true).expect("raw");
            let raw = attrs(slave);
            assert_eq!(raw.c_lflag & (libc::ICANON | libc::ECHO | libc::IEXTEN), 0);
            assert_eq!(raw.c_iflag & (libc::ICRNL | libc::IXON), 0);
            assert_ne!(raw.c_lflag & libc::ISIG, 0, "Ctrl-C must still break");
            assert_eq!((raw.c_cc[libc::VMIN], raw.c_cc[libc::VTIME]), (1, 0));
            assert_eq!(raw.c_cc[libc::VQUIT], libc::_POSIX_VDISABLE);
            assert_eq!(raw.c_cc[libc::VSUSP], libc::_POSIX_VDISABLE);
            assert_ne!(raw.c_oflag & libc::OPOST, 0, "output is left alone");

            term.set_raw(false).expect("cooked");
            let back = attrs(slave);
            assert_eq!(back.c_lflag & LFLAG_BITS, original.c_lflag & LFLAG_BITS);
            assert_eq!(back.c_iflag, original.c_iflag);
            assert_eq!(back.c_cc[libc::VQUIT], original.c_cc[libc::VQUIT]);
            close(&[master, slave]);
        }

        #[test]
        fn restore_puts_back_what_the_first_switch_saved_even_after_raw_315() {
            // The exit hook's job: whatever state the guest left it in.
            let (master, slave) = pty();
            let original = attrs(slave);
            let mut term = Term::new(slave);
            term.set_raw(true).expect("raw");
            term.restore();
            assert_eq!(
                attrs(slave).c_lflag & LFLAG_BITS,
                original.c_lflag & LFLAG_BITS
            );
            assert_eq!(attrs(slave).c_iflag, original.c_iflag);
            // And with nothing saved it changes nothing.
            Term::new(slave).restore();
            assert_eq!(
                attrs(slave).c_lflag & LFLAG_BITS,
                original.c_lflag & LFLAG_BITS
            );
            close(&[master, slave]);
        }

        #[test]
        fn raw_mode_delivers_a_key_without_a_newline_and_ready_sees_it_315() {
            let (master, slave) = pty();
            let mut term = Term::new(slave);
            term.set_raw(true).expect("raw");

            assert!(
                !fd_ready(slave, Duration::from_millis(20)),
                "nothing typed yet"
            );
            assert_eq!(unsafe { libc::write(master, b"a".as_ptr().cast(), 1) }, 1);
            assert!(
                fd_ready(slave, Duration::from_secs(2)),
                "a single key, no Return, is available in raw mode"
            );
            let mut buf = [0u8; 16];
            assert_eq!(read_fd(slave, &mut buf).expect("read"), 1);
            assert_eq!(buf[0], b'a');

            // Return arrives as CR, as the Amiga keyboard sends it.
            assert_eq!(unsafe { libc::write(master, b"\r".as_ptr().cast(), 1) }, 1);
            assert_eq!(read_fd(slave, &mut buf).expect("read"), 1);
            assert_eq!(buf[0], b'\r');
            close(&[master, slave]);
        }

        #[test]
        fn cooked_mode_holds_a_key_until_return_315() {
            // The contrast that makes raw mode matter.
            let (master, slave) = pty();
            assert_eq!(unsafe { libc::write(master, b"a".as_ptr().cast(), 1) }, 1);
            assert!(
                !fd_ready(slave, Duration::from_millis(100)),
                "cooked: a partial line is not readable"
            );
            assert_eq!(unsafe { libc::write(master, b"\n".as_ptr().cast(), 1) }, 1);
            assert!(fd_ready(slave, Duration::from_secs(2)));
            close(&[master, slave]);
        }

        #[test]
        fn pump_takes_break_keys_out_and_keeps_the_rest_in_order_315() {
            let (master, slave) = pty();
            let mut term = Term::new(slave);
            term.set_raw(true).expect("raw");
            let mut ahead = std::collections::VecDeque::new();

            assert_eq!(pump_from(slave, &mut ahead), 0, "nothing typed: no wait");
            assert_eq!(
                unsafe { libc::write(master, b"a\x04b\x06".as_ptr().cast(), 4) },
                4
            );
            let raised = pump_from(slave, &mut ahead);
            assert_eq!(
                raised,
                crate::exectask::SIGBREAKF_CTRL_D | crate::exectask::SIGBREAKF_CTRL_F
            );
            assert_eq!(ahead.iter().copied().collect::<Vec<_>>(), b"ab");
            close(&[master, slave]);
        }

        #[test]
        fn a_short_timeout_is_not_rounded_down_to_a_zero_poll_315() {
            assert_eq!(poll_millis(Duration::ZERO), 0);
            assert_eq!(poll_millis(Duration::from_micros(100)), 1);
            assert_eq!(poll_millis(Duration::from_micros(1_000)), 1);
            assert_eq!(poll_millis(Duration::from_micros(1_001)), 2);
            assert_eq!(poll_millis(Duration::from_secs(u64::MAX / 2)), i32::MAX);
        }
    }
}

#[cfg(test)]
mod resize_tests {
    use super::*;

    #[test]
    fn the_size_window_report_is_what_kickstart_sends_488() {
        // `CSI 12;0;0;0;x;y;0;0|`, read off the console of Kickstart 3.1
        // (40.68) and 3.2 in Copperline: qualifiers 0, the time 0;0.
        assert_eq!(SIZE_WINDOW_REPORT[0], 0x9B);
        assert_eq!(&SIZE_WINDOW_REPORT[1..], b"12;0;0;0;0;0;0;0|");
    }

    #[test]
    fn a_resize_is_reported_only_for_a_raw_terminal_that_asked_488() {
        let class12 = 1 << RAW_EVENT_SIZE_WINDOW;
        assert!(size_window_report_due(class12, true, true));
        // Not asked for, or only other classes.
        assert!(!size_window_report_due(0, true, true));
        assert!(!size_window_report_due(1 << 2 | 1 << 11, true, true));
        // A cooked console is line input; a stdin that is no terminal has no
        // console.
        assert!(!size_window_report_due(class12, true, false));
        assert!(!size_window_report_due(class12, false, true));
    }

    #[cfg(unix)]
    mod pipes {
        use super::*;
        use std::time::Duration;

        fn pipe() -> (i32, i32) {
            let mut fds = [0i32; 2];
            assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
            let flags = unsafe { libc::fcntl(fds[0], libc::F_GETFL) };
            unsafe { libc::fcntl(fds[0], libc::F_SETFL, flags | libc::O_NONBLOCK) };
            (fds[0], fds[1])
        }

        fn put(fd: i32) {
            let byte = 1u8;
            assert_eq!(
                unsafe { libc::write(fd, (&byte as *const u8).cast(), 1) },
                1
            );
        }

        #[test]
        fn a_byte_on_the_resize_pipe_wakes_the_wait_and_draining_ends_it_488() {
            let (key_r, key_w) = pipe();
            let (resize_r, resize_w) = pipe();
            let wait = Some(Duration::ZERO);
            assert_eq!(unix::poll_key_or_resize(key_r, resize_r, wait), (0, false));

            put(resize_w);
            put(resize_w);
            assert_eq!(unix::poll_key_or_resize(key_r, resize_r, wait), (0, true));
            unix::drain_fd(resize_r);
            assert_eq!(
                unix::poll_key_or_resize(key_r, resize_r, wait),
                (0, false),
                "both bytes read out"
            );

            // A key is its own wake, and not a resize.
            put(key_w);
            let (revents, resize) = unix::poll_key_or_resize(key_r, resize_r, wait);
            assert!(revents & libc::POLLIN != 0 && !resize);
            for fd in [key_r, key_w, resize_r, resize_w] {
                unsafe { libc::close(fd) };
            }
        }

        #[test]
        fn a_closed_descriptor_ends_a_wait_so_the_read_reports_it_488() {
            // POLLNVAL, as stdin closed under the guest would give: not a
            // wait to go round again.
            assert!(unix::key_ready(libc::POLLNVAL));
            assert!(unix::key_ready(libc::POLLHUP));
            assert!(!unix::key_ready(0));
        }

        #[test]
        fn a_resize_from_before_the_guest_asked_is_forgotten_488() {
            // Run alone in this module: the flag is the process's.
            let (resize_r, resize_w) = pipe();
            unix::set_resize_pipe_for_test(resize_r, resize_w);
            put(resize_w);
            unix::mark_resize_pending_for_test();
            assert!(unix::resize_pending());
            unix::forget_pending_resize();
            assert!(!unix::resize_pending(), "the flag");
            // (poll ignores a negative descriptor, so only the pipe counts.)
            assert_eq!(
                unix::poll_key_or_resize(-1, resize_r, Some(Duration::ZERO)),
                (0, false),
                "and the byte on the pipe"
            );
            unix::set_resize_pipe_for_test(-1, -1);
            unsafe {
                libc::close(resize_r);
                libc::close(resize_w);
            }
        }

        #[test]
        fn a_wait_with_nothing_to_wake_it_times_out_488() {
            let (key_r, key_w) = pipe();
            let (resize_r, resize_w) = pipe();
            let started = std::time::Instant::now();
            let result = unix::poll_key_or_resize(key_r, resize_r, Some(Duration::from_millis(30)));
            assert_eq!(result, (0, false));
            assert!(started.elapsed() >= Duration::from_millis(25));
            for fd in [key_r, key_w, resize_r, resize_w] {
                unsafe { libc::close(fd) };
            }
        }
    }
}
