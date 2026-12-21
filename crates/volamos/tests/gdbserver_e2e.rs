//! End-to-end tests of `--gdbserver` against the real binary: each test
//! starts volamos waiting for a debugger, then plays gdb's part over the
//! socket, speaking the Remote Serial Protocol by hand.
//!
//! No gdb is needed, and none is used: what these tests pin down is what
//! volamos answers, packet by packet, which a gdb session would only show
//! indirectly. The guest programs are tiny hunk executables assembled by
//! hand here (same approach as `exit_codes_e2e.rs`).

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, Command, Stdio};
use std::time::Duration;

/// `moveq #5,d0 ; moveq #2,d1 ; add.l d1,d0 ; rts` -- returns 7.
const ADD_PROGRAM: [u16; 4] = [0x7005, 0x7202, 0xD081, 0x4E75];

/// `bra.s *` -- never returns.
const LOOP_PROGRAM: [u16; 1] = [0x60FE];

/// `moveq #5,d0 ; dc.w $4AFC` -- runs into the 68000 `ILLEGAL` instruction.
const ILLEGAL_PROGRAM: [u16; 2] = [0x7005, 0x4AFC];

/// `addq.l #1,d0 ; bra.s *-2` -- counts in D0, forever.
const COUNT_PROGRAM: [u16; 2] = [0x5280, 0x60FC];

/// Reads through a NULL pointer at two places, the first one twice, and
/// returns 7.
///
/// ```text
///         moveq   #1,d2
/// loop:   move.w  8.w,d1          ; a site, run twice
///         dbra    d2,loop
///         move.w  10.w,d1         ; another site
///         moveq   #7,d0
///         rts
/// ```
const NULL_READ_PROGRAM: [u16; 9] = [
    0x7401, 0x3238, 0x0008, 0x51CA, 0xFFFA, 0x3238, 0x000A, 0x7007, 0x4E75,
];

/// Sleeps in `dos.library`'s `Delay(10)`, a fifth of a second, forever:
/// three instructions of its own between two calls.
///
/// ```text
///         move.l  4.w,a6
///         lea     dosname(pc),a1
///         moveq   #0,d0
///         jsr     -552(a6)        ; OpenLibrary
///         move.l  d0,a6
/// loop:   moveq   #10,d1
///         jsr     -198(a6)        ; Delay
///         bra.s   loop
/// dosname: dc.b   "dos.library",0
/// ```
const SLEEP_PROGRAM: [u16; 18] = [
    0x2C78, 0x0004, 0x43FA, 0x0012, 0x7000, 0x4EAE, 0xFDD8, 0x2C40, 0x720A, 0x4EAE, 0xFF3A, 0x60F8,
    0x646F, 0x732E, 0x6C69, 0x6272, 0x6172, 0x7900,
];

/// A hunk executable: a code hunk holding `code`, then, if not 0, a data
/// hunk of `data_longs` zero longwords and a BSS hunk of `bss_longs`.
fn hunk_file(code: &[u16], data_longs: u32, bss_longs: u32) -> Vec<u8> {
    let mut code: Vec<u8> = code.iter().flat_map(|w| w.to_be_bytes()).collect();
    while !code.len().is_multiple_of(4) {
        code.push(0);
    }
    let code_longs = (code.len() / 4) as u32;
    let mut sizes = vec![code_longs];
    sizes.extend(
        [data_longs, bss_longs]
            .into_iter()
            .filter(|&longs| longs != 0),
    );

    let mut out = Vec::new();
    let mut long = |v: u32| out.extend_from_slice(&v.to_be_bytes());
    long(0x3F3); // HUNK_HEADER
    long(0); // no resident libraries
    long(sizes.len() as u32); // table size
    long(0); // first
    long(sizes.len() as u32 - 1); // last
    for &size in &sizes {
        long(size);
    }
    long(0x3E9); // HUNK_CODE
    long(code_longs);
    out.extend_from_slice(&code);
    let mut long = |v: u32| out.extend_from_slice(&v.to_be_bytes());
    long(0x3F2); // HUNK_END
    if data_longs != 0 {
        long(0x3EA); // HUNK_DATA
        long(data_longs);
        for _ in 0..data_longs {
            long(0);
        }
        long(0x3F2);
    }
    if bss_longs != 0 {
        long(0x3EB); // HUNK_BSS
        long(bss_longs);
        long(0x3F2);
    }
    out
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("volamos-gdbserver-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        TempDir(path)
    }
    fn write(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.0.join(name);
        fs::write(&path, bytes).unwrap();
        path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The volamos under test, with no home directory to find a `~/.volamos`
/// in: what the person running the tests has configured (a `TIMEOUT`,
/// say, which `--gdbserver` announces it ignores) is not part of them.
fn volamos() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_volamos"));
    command.env_remove("HOME");
    command
}

/// A connection to volamos at `addr`, set up for a test's small packets.
fn connect(addr: &str) -> TcpStream {
    let stream = TcpStream::connect(addr).expect("connect to volamos");
    // Without this each exchange waits out the kernel's delayed
    // acknowledgement.
    stream.set_nodelay(true).unwrap();
    // A reply that never comes fails the test instead of hanging it.
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    stream
}

/// A volamos waiting on `--gdbserver`, and this test's connection to it.
struct Session {
    child: Child,
    stderr: BufReader<ChildStderr>,
    /// Where volamos listens.
    addr: String,
    stream: TcpStream,
}

impl Session {
    /// Starts `program` under `--gdbserver 0` and connects to the port
    /// volamos reports on stderr.
    fn start(program: &Path) -> Self {
        Self::start_with(&["--gdbserver", "0"], program, &[])
    }

    /// Starts `program` with volamos `flags`, which include `--gdbserver`,
    /// and guest arguments `args`, and connects to the address volamos
    /// reports on stderr.
    fn start_with(flags: &[&str], program: &Path, args: &[&str]) -> Self {
        let mut child = volamos()
            .args(flags)
            .arg(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("run volamos");
        let mut stderr = BufReader::new(child.stderr.take().unwrap());
        let mut line = String::new();
        stderr.read_line(&mut line).unwrap();
        // "waiting for gdb on ADDR", or "listening on ADDR" for a program
        // that starts without one.
        let line = line.trim_end();
        let addr = line
            .strip_prefix("volamos: gdbserver: waiting for gdb on ")
            .or_else(|| line.strip_prefix("volamos: gdbserver: listening on "))
            .unwrap_or_else(|| panic!("unexpected first line on stderr: {line:?}"));
        let addr = addr.to_string();
        Session {
            stream: connect(&addr),
            child,
            stderr,
            addr,
        }
    }

    /// Connects again, to a volamos that goes on listening
    /// (`--gdbserver-nowait`), in place of the connection this had.
    fn reconnect(&mut self) {
        self.stream = connect(&self.addr);
    }

    fn send(&mut self, packet: &str) {
        let sum = packet.bytes().fold(0u8, |sum, b| sum.wrapping_add(b));
        write!(self.stream, "${packet}#{sum:02x}").unwrap();
    }

    fn byte(&mut self) -> u8 {
        let mut byte = [0];
        self.stream
            .read_exact(&mut byte)
            .expect("a byte from volamos");
        byte[0]
    }

    /// Reads one packet, acknowledges it, and returns its text with the
    /// protocol's run-length encoding undone.
    fn receive(&mut self) -> String {
        while self.byte() != b'$' {}
        let mut text = Vec::new();
        loop {
            match self.byte() {
                b'#' => break,
                // `X*n`: X is followed by n - 29 more copies of itself.
                b'*' => {
                    let repeated = *text.last().expect("a byte to repeat");
                    let count = self.byte() - 29;
                    text.extend(std::iter::repeat_n(repeated, usize::from(count)));
                }
                byte => text.push(byte),
            }
        }
        self.byte();
        self.byte();
        self.stream.write_all(b"+").unwrap();
        // Binary replies (host I/O) are not UTF-8; what is asserted on them is ASCII.
        String::from_utf8_lossy(&text).into_owned()
    }

    fn request(&mut self, packet: &str) -> String {
        self.send(packet);
        self.receive()
    }

    /// What a `monitor` command prints: gdb sends its text in hex, and the
    /// output comes back as `O` packets, in hex too, before the `OK`.
    fn monitor(&mut self, command: &str) -> String {
        let hex: String = command.bytes().map(|b| format!("{b:02x}")).collect();
        self.send(&format!("qRcmd,{hex}"));
        let mut output = Vec::new();
        loop {
            let reply = self.receive();
            if reply == "OK" {
                return String::from_utf8(output).unwrap();
            }
            let hex = reply
                .strip_prefix('O')
                .unwrap_or_else(|| panic!("monitor reply {reply:?}"));
            for digits in hex.as_bytes().chunks(2) {
                let digits = std::str::from_utf8(digits).unwrap();
                output.push(u8::from_str_radix(digits, 16).unwrap());
            }
        }
    }

    /// Register `number`, read on its own with a `p` packet.
    fn register(&mut self, number: u32) -> u32 {
        let reply = self.request(&format!("p{number:x}"));
        u32::from_str_radix(&reply, 16).unwrap_or_else(|_| panic!("register reply {reply:?}"))
    }

    /// Closes the connection and waits for volamos: its exit code, and
    /// what it printed to stdout and to stderr after the first line.
    fn finish(mut self) -> (Option<i32>, String, String) {
        drop(self.stream);
        let mut stderr = String::new();
        self.stderr.read_to_string(&mut stderr).unwrap();
        let mut stdout = String::new();
        self.child
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut stdout)
            .unwrap();
        let status = self.child.wait().unwrap();
        (status.code(), stdout, stderr)
    }
}

/// The signal number of a stop reply: `S05`, or `T05` followed by details
/// once the client has said which ones it understands.
fn stop_signal(reply: &str) -> u8 {
    assert!(
        reply.starts_with('S') || reply.starts_with('T'),
        "not a stop reply: {reply:?}"
    );
    u8::from_str_radix(&reply[1..3], 16).unwrap()
}

const SIGINT: u8 = 2;
const SIGTRAP: u8 = 5;
const SIGABRT: u8 = 6;
const SIGSEGV: u8 = 11;

/// The `Text=`, `Data=` and `Bss=` values of a `qOffsets` reply.
fn offsets(reply: &str) -> Vec<(String, u32)> {
    reply
        .split(';')
        .map(|field| {
            let (name, value) = field.split_once('=').expect("name=value");
            (name.to_string(), u32::from_str_radix(value, 16).unwrap())
        })
        .collect()
}

const REG_D0: u32 = 0;
const REG_D1: u32 = 1;
const REG_A6: u32 = 14;
const REG_A7: u32 = 15;
const REG_PC: u32 = 17;

#[test]
fn gdb_finds_the_program_loaded_and_stopped_at_its_first_instruction() {
    let dir = TempDir::new("attach");
    let mut gdb = Session::start(&dir.write("add", &hunk_file(&ADD_PROGRAM, 0, 0)));

    assert_eq!(stop_signal(&gdb.request("?")), SIGTRAP);

    // gdb's m68k `g` packet: 18 integer registers of 8 hex digits, then
    // 108 bytes of FPU registers, unavailable on the default 68000.
    let registers = gdb.request("g");
    assert_eq!(registers.len(), (18 * 4 + 108) * 2);
    assert!(
        registers[18 * 8..].bytes().all(|b| b == b'x'),
        "{registers}"
    );
    let pc = u32::from_str_radix(&registers[17 * 8..18 * 8], 16).unwrap();
    assert_eq!(gdb.register(REG_PC), pc);
    assert_eq!(
        gdb.register(REG_D0),
        1,
        "D0 is as AmigaDOS starts a program, the length of its argument line (a lone \
         newline): the program's own moveq #5,d0 has not run"
    );

    // The first instruction is where the code hunk was loaded.
    let offsets = offsets(&gdb.request("qOffsets"));
    assert_eq!(offsets[0], ("Text".to_string(), pc));
    assert_eq!(gdb.request(&format!("m{pc:x},4")), "70057202");

    gdb.send("k");
    let (code, _, stderr) = gdb.finish();
    assert_eq!(code, Some(98));
    assert_eq!(stderr, "volamos: --gdbserver: killed by the debugger\n");
}

#[test]
fn gdb_runs_to_a_breakpoint_steps_changes_a_register_and_sees_the_exit() {
    let dir = TempDir::new("step");
    let mut gdb = Session::start(&dir.write("add", &hunk_file(&ADD_PROGRAM, 0, 0)));
    // As gdb does on connecting: it is then told why the program stopped.
    let features = gdb.request("qSupported:swbreak+");
    assert!(features.contains("swbreak+"), "{features:?}");
    let start = gdb.register(REG_PC);

    assert_eq!(gdb.request(&format!("Z0,{:x},2", start + 4)), "OK");
    let stop = gdb.request("c");
    assert_eq!(stop_signal(&stop), SIGTRAP);
    assert!(stop.contains("swbreak"), "{stop:?}");
    assert_eq!(gdb.register(REG_PC), start + 4);
    assert_eq!(
        (gdb.register(REG_D0), gdb.register(REG_D1)),
        (5, 2),
        "both moveqs ran, the add under the breakpoint did not"
    );
    // The breakpoint is a comparison, not an opcode patched into the code.
    assert_eq!(gdb.request(&format!("m{:x},2", start + 4)), "d081");

    // Stepping from the breakpoint runs the instruction under it.
    assert_eq!(stop_signal(&gdb.request("s")), SIGTRAP);
    assert_eq!(gdb.register(REG_PC), start + 6);
    assert_eq!(gdb.register(REG_D0), 7);

    assert_eq!(gdb.request(&format!("z0,{:x},2", start + 4)), "OK");
    assert_eq!(gdb.request("P0=0000002a"), "OK");
    assert_eq!(
        gdb.request("c"),
        "W2a",
        "the program returns the changed D0"
    );

    let (code, _, stderr) = gdb.finish();
    assert_eq!(code, Some(42));
    assert_eq!(stderr, "");
}

#[test]
fn qoffsets_reports_how_far_each_hunk_moved_from_where_it_was_linked() {
    // The linker laid the hunks out one after the other from address 0
    // (code 0..8, data 8..20, bss 20..40). The program is loaded as a seglist
    // (issue #680): each hunk is its own block, a multiple of 8 bytes, behind
    // an 8-byte header, so the data hunk sits 16 bytes and the bss 40 bytes
    // past the code, and each moved by its own distance.
    let dir = TempDir::new("offsets");
    let mut gdb = Session::start(&dir.write("three", &hunk_file(&ADD_PROGRAM, 3, 5)));
    let start = gdb.register(REG_PC);

    let offsets = offsets(&gdb.request("qOffsets"));

    assert_eq!(
        offsets,
        [
            ("Text".to_string(), start),
            ("Data".to_string(), start + 8),
            ("Bss".to_string(), start + 20),
        ]
    );

    assert_eq!(gdb.request("D"), "OK");
    assert_eq!(gdb.finish().0, Some(7));
}

#[test]
fn an_interrupt_stops_a_running_program() {
    let dir = TempDir::new("interrupt");
    let mut gdb = Session::start(&dir.write("loop", &hunk_file(&LOOP_PROGRAM, 0, 0)));
    let start = gdb.register(REG_PC);

    gdb.send("c");
    std::thread::sleep(Duration::from_millis(100));
    gdb.stream.write_all(&[0x03]).unwrap();

    assert_eq!(stop_signal(&gdb.receive()), SIGINT);
    assert_eq!(
        gdb.register(REG_PC),
        start,
        "still in its one-instruction loop"
    );

    gdb.send("k");
    assert_eq!(gdb.finish().0, Some(98));
}

#[test]
fn a_runtime_error_stops_in_gdb_as_a_signal_and_still_ends_the_run() {
    let dir = TempDir::new("fault");
    let mut gdb = Session::start(&dir.write("illegal", &hunk_file(&ILLEGAL_PROGRAM, 0, 0)));
    let start = gdb.register(REG_PC);

    assert_eq!(stop_signal(&gdb.request("c")), SIGSEGV);
    // The registers are those of the failure, and the program counter is
    // at the instruction that failed, not past it.
    assert_eq!(gdb.register(REG_PC), start + 2);
    assert_eq!(gdb.register(REG_D0), 5);

    // Continuing cannot go anywhere: the program is gone, with the signal.
    assert_eq!(gdb.request("c"), "X0b");

    let (code, _, stderr) = gdb.finish();
    assert_eq!(code, Some(98));
    assert!(
        stderr.starts_with("volamos: gdbserver: unexpected CPU stop at "),
        "the error is shown when it happens: {stderr:?}"
    );
    assert_eq!(
        stderr.lines().count(),
        2,
        "and again as the reason the run ended: {stderr:?}"
    );
}

#[test]
fn a_sanitizer_violation_stops_in_gdb_once_per_site_and_the_program_goes_on() {
    let dir = TempDir::new("violation");
    let program = dir.write("null", &hunk_file(&NULL_READ_PROGRAM, 0, 0));
    let mut gdb = Session::start_with(&["--sanitize-lowmem", "--gdbserver", "0"], &program, &[]);
    let start = gdb.register(REG_PC);

    // The read has happened: the program counter is past it.
    assert_eq!(stop_signal(&gdb.request("c")), SIGSEGV);
    assert_eq!(gdb.register(REG_PC), start + 6);
    // The loop runs the same read again without a stop, to the next site.
    assert_eq!(stop_signal(&gdb.request("c")), SIGSEGV);
    assert_eq!(gdb.register(REG_PC), start + 14);
    assert_eq!(gdb.request("c"), "W07");

    let (code, _, stderr) = gdb.finish();
    assert_eq!(code, Some(99), "the violations still fail the run");
    let stops: Vec<&str> = stderr
        .lines()
        .filter(|l| l.starts_with("volamos: gdbserver: sanitizer: invalid 2-byte read at "))
        .collect();
    assert_eq!(
        stops.len(),
        2,
        "one line per stop, when it happens: {stderr:?}"
    );
    assert!(stops[0].contains("at 0x00000008"), "{stderr:?}");
    assert!(
        stderr.contains("sanitizer: 2 site(s), 3 violation(s):"),
        "and the report at exit: {stderr:?}"
    );
}

#[test]
fn a_violation_in_a_library_calls_own_access_is_only_reported_at_exit() {
    // Has its own name, 8 bytes with the NUL, written into a 4-byte
    // block: the overrun is `GetProgramName`'s, not an instruction's.
    //
    //         move.l  4.w,a6
    //         moveq   #4,d0
    //         moveq   #0,d1
    //         jsr     -198(a6)        ; AllocMem
    //         move.l  d0,d5
    //         lea     dosname(pc),a1
    //         moveq   #0,d0
    //         jsr     -552(a6)        ; OpenLibrary
    //         move.l  d0,a6
    //         move.l  d5,d1
    //         moveq   #64,d2
    //         jsr     -576(a6)        ; GetProgramName
    //         moveq   #7,d0
    //         rts
    // dosname: dc.b   "dos.library",0
    let dir = TempDir::new("violation-call");
    let program = dir.write(
        "overrun",
        &hunk_file(
            &[
                0x2C78, 0x0004, 0x7004, 0x7200, 0x4EAE, 0xFF3A, 0x2A00, 0x43FA, 0x0016, 0x7000,
                0x4EAE, 0xFDD8, 0x2C40, 0x2205, 0x7440, 0x4EAE, 0xFDC0, 0x7007, 0x4E75, 0x646F,
                0x732E, 0x6C69, 0x6272, 0x6172, 0x7900,
            ],
            0,
            0,
        ),
    );
    let mut gdb = Session::start_with(&["--sanitize", "--gdbserver", "0"], &program, &[]);

    assert_eq!(gdb.request("c"), "W07", "no stop");

    let (code, _, stderr) = gdb.finish();
    assert_eq!(code, Some(99), "the violation still fails the run");
    assert!(
        !stderr.contains("volamos: gdbserver: sanitizer:"),
        "{stderr:?}"
    );
    assert!(
        stderr.contains("sanitizer: 1 site(s)"),
        "it is in the report at exit: {stderr:?}"
    );
}

#[test]
fn a_step_over_an_instruction_with_a_violation_stops_as_the_violation() {
    let dir = TempDir::new("violation-step");
    let program = dir.write("null", &hunk_file(&NULL_READ_PROGRAM, 0, 0));
    let mut gdb = Session::start_with(&["--sanitize-lowmem", "--gdbserver", "0"], &program, &[]);
    let start = gdb.register(REG_PC);

    assert_eq!(stop_signal(&gdb.request("s")), SIGTRAP);
    assert_eq!(stop_signal(&gdb.request("s")), SIGSEGV);
    assert_eq!(gdb.register(REG_PC), start + 6, "the step is complete");
    assert_eq!(stop_signal(&gdb.request("s")), SIGTRAP);
    assert_eq!(gdb.register(REG_PC), start + 2, "back at the loop");

    gdb.send("k");
    assert_eq!(gdb.finish().0, Some(98));
}

#[test]
fn without_a_sanitizer_a_null_read_does_not_stop() {
    let dir = TempDir::new("violation-off");
    let mut gdb = Session::start(&dir.write("null", &hunk_file(&NULL_READ_PROGRAM, 0, 0)));

    assert_eq!(gdb.request("c"), "W07");
    assert_eq!(gdb.finish().0, Some(7));
}

#[test]
fn a_library_call_that_fails_stops_in_gdb_on_the_calls_vector() {
    // movea.l 4.w,a6; jsr -24(a6); rts: exec.library's fourth vector is
    // reserved, and nothing services it.
    let dir = TempDir::new("unknown-call");
    let program = dir.write(
        "call",
        &hunk_file(&[0x2C78, 0x0004, 0x4EAE, 0xFFE8, 0x4E75], 0, 0),
    );
    let mut gdb = Session::start(&program);

    assert_eq!(stop_signal(&gdb.request("c")), SIGABRT);

    // Not two bytes on, in the middle of the next vector.
    let exec = gdb.register(REG_A6);
    assert_eq!(gdb.register(REG_PC), exec - 24);
    gdb.send("k");
    assert_eq!(gdb.finish().0, Some(98));
}

#[test]
fn a_step_over_a_wild_jump_ends_where_it_went_and_gdb_can_put_the_program_back() {
    // jmp $f00000; moveq #7,d0; rts
    let dir = TempDir::new("wild-jump");
    let program = dir.write(
        "jump",
        &hunk_file(&[0x4EF9, 0x00F0, 0x0000, 0x7007, 0x4E75], 0, 0),
    );
    let mut gdb = Session::start(&program);
    let start = gdb.register(REG_PC);

    assert_eq!(stop_signal(&gdb.request("s")), SIGTRAP);
    assert_eq!(gdb.register(REG_PC), 0x00F0_0000);

    // The run has not failed yet: with the program counter back in the
    // program, it goes on to its end.
    assert_eq!(gdb.request(&format!("P11={:08x}", start + 6)), "OK");
    assert_eq!(gdb.request("c"), "W07");
    assert_eq!(gdb.finish().0, Some(7));
}

#[test]
fn registers_written_together_keep_each_modes_stack_pointer() {
    // What gdb does for `set $ps = ...`: it writes back all the registers
    // it read, with the status register changed. Its A7 is the stack
    // pointer of the mode the CPU was in.
    fn change_mode(gdb: &mut Session) {
        let registers = gdb.request("g");
        let status = u32::from_str_radix(&registers[16 * 8..17 * 8], 16).unwrap();
        let written = format!(
            "{}{:08x}{}",
            &registers[..16 * 8],
            status ^ 0x2000,
            &registers[17 * 8..18 * 8]
        );
        assert_eq!(gdb.request(&format!("G{written}")), "OK");
    }
    let dir = TempDir::new("supervisor");
    let mut gdb = Session::start(&dir.write("add", &hunk_file(&ADD_PROGRAM, 0, 0)));
    let first = gdb.register(REG_A7);

    // Into the other of user and supervisor mode, which gets a stack
    // pointer of its own.
    change_mode(&mut gdb);
    let second = 0x0001_2340;
    assert_eq!(gdb.request(&format!("Pf={second:08x}")), "OK");

    // And back: the first mode's is as it was, and so is the second's.
    change_mode(&mut gdb);
    assert_eq!(gdb.register(REG_A7), first);
    change_mode(&mut gdb);
    assert_eq!(gdb.register(REG_A7), second);

    gdb.send("k");
    assert_eq!(gdb.finish().0, Some(98));
}

#[test]
fn with_a_cpu_library_gdb_still_finds_the_program_at_its_first_instruction() {
    let fixtures = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures");
    let library = format!("{fixtures}/testlib");
    let mut gdb = Session::start_with(
        &["--gdbserver", "0", "--cpu-library", &library],
        Path::new(&format!("{fixtures}/hello")),
        &[],
    );

    // The prologue that opens the library has run: the library is loaded,
    // and the program has not started.
    let offsets = offsets(&gdb.request("qOffsets"));
    assert_eq!(offsets[0], ("Text".to_string(), gdb.register(REG_PC)));
    let segments = gdb.monitor("segments");
    assert!(segments.contains("testlib"), "{segments}");

    // And a breakpoint on that first instruction stops, as without the
    // library.
    let entry = gdb.register(REG_PC);
    assert_eq!(gdb.request(&format!("Z0,{entry:x},2")), "OK");
    assert_eq!(stop_signal(&gdb.request("c")), SIGTRAP);
    assert_eq!(gdb.register(REG_PC), entry);
    assert_eq!(gdb.request(&format!("z0,{entry:x},2")), "OK");

    assert_eq!(gdb.request("D"), "OK");
    let (code, stdout, _) = gdb.finish();
    assert_eq!(code, Some(0));
    assert_eq!(stdout, "Hello from volamos\n");
}

#[test]
fn a_timeout_from_a_config_file_does_not_keep_a_program_from_being_debugged() {
    let dir = TempDir::new("config-timeout");
    let program = dir.write("add", &hunk_file(&ADD_PROGRAM, 0, 0));
    dir.write(".volamos", b"TIMEOUT=5\n");
    let mut child = volamos()
        .current_dir(&dir.0)
        .args(["--gdbserver", "0"])
        .arg(&program)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run volamos");
    let mut stderr = BufReader::new(child.stderr.take().unwrap());
    let mut lines = [String::new(), String::new()];
    for line in &mut lines {
        stderr.read_line(line).unwrap();
    }
    child.kill().unwrap();
    child.wait().unwrap();

    assert_eq!(
        lines[0],
        "volamos: gdbserver: ignoring the config file's TIMEOUT\n"
    );
    assert!(lines[1].contains("waiting for gdb on "), "{lines:?}");
}

#[test]
fn detaching_lets_the_program_run_on_to_its_own_exit_code() {
    let dir = TempDir::new("detach");
    let mut gdb = Session::start(&dir.write("add", &hunk_file(&ADD_PROGRAM, 0, 0)));

    assert_eq!(stop_signal(&gdb.request("s")), SIGTRAP);
    assert_eq!(gdb.request("D"), "OK");

    let (code, _, stderr) = gdb.finish();
    assert_eq!(code, Some(7));
    assert_eq!(stderr, "");
}

#[test]
fn an_interrupt_stops_a_program_that_sleeps_in_library_calls() {
    // Three instructions per fifth of a second: counting instructions
    // alone, the stub would not look at the connection for hours.
    let dir = TempDir::new("sleep");
    let mut gdb = Session::start(&dir.write("sleep", &hunk_file(&SLEEP_PROGRAM, 0, 0)));
    let start = gdb.register(REG_PC);

    gdb.send("c");
    std::thread::sleep(Duration::from_millis(300));
    gdb.stream.write_all(&[0x03]).unwrap();

    assert_eq!(stop_signal(&gdb.receive()), SIGINT);
    let pc = gdb.register(REG_PC);
    assert!(
        (start + 16..=start + 22).contains(&pc),
        "in its Delay loop, between two calls: {:#x}",
        pc - start
    );

    gdb.send("k");
    assert_eq!(gdb.finish().0, Some(98));
}

#[test]
fn an_instruction_written_by_gdb_is_the_one_that_runs() {
    let dir = TempDir::new("patch");
    let mut gdb = Session::start(&dir.write("count", &hunk_file(&COUNT_PROGRAM, 0, 0)));
    let start = gdb.register(REG_PC);

    // Twice round the loop, so the instruction has run before it changes.
    for _ in 0..4 {
        assert_eq!(stop_signal(&gdb.request("s")), SIGTRAP);
    }
    let count = gdb.register(REG_D0);
    assert_eq!(gdb.register(REG_PC), start);

    // addq.l #1,d0 becomes addq.l #2,d0.
    assert_eq!(gdb.request(&format!("M{start:x},2:5480")), "OK");
    assert_eq!(stop_signal(&gdb.request("s")), SIGTRAP);

    assert_eq!(gdb.register(REG_D0), count + 2);

    gdb.send("k");
    assert_eq!(gdb.finish().0, Some(98));
}

#[test]
fn a_lost_connection_ends_the_run_with_an_error() {
    let dir = TempDir::new("lost");
    let mut gdb = Session::start(&dir.write("loop", &hunk_file(&LOOP_PROGRAM, 0, 0)));

    gdb.send("c");
    std::thread::sleep(Duration::from_millis(100));

    // Closing the connection is all `finish` does first.
    let (code, _, stderr) = gdb.finish();
    assert_eq!(code, Some(98));
    assert!(stderr.starts_with("volamos: --gdbserver: "), "{stderr:?}");
}

#[cfg(unix)]
#[test]
fn ctrl_c_while_waiting_for_gdb_ends_the_wait() {
    let dir = TempDir::new("wait");
    let program = dir.write("add", &hunk_file(&ADD_PROGRAM, 0, 0));
    let mut child = volamos()
        .args(["--gdbserver", "0"])
        .arg(&program)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run volamos");
    let mut stderr = BufReader::new(child.stderr.take().unwrap());
    let mut line = String::new();
    stderr.read_line(&mut line).unwrap();
    assert!(line.contains("waiting for gdb"), "{line:?}");

    // SAFETY: `kill` on the child this test started and has not yet
    // waited for, so the process id is still its own.
    let killed = unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGINT) };
    assert_eq!(killed, 0);

    let mut rest = String::new();
    stderr.read_to_string(&mut rest).unwrap();
    assert_eq!(child.wait().unwrap().code(), Some(98));
    assert_eq!(
        rest,
        "volamos: --gdbserver: interrupted while waiting for gdb\n"
    );
}

#[test]
fn monitor_segments_lists_the_programs_hunks() {
    let dir = TempDir::new("segments");
    let mut gdb = Session::start(&dir.write("three", &hunk_file(&ADD_PROGRAM, 3, 5)));
    let code = gdb.register(REG_PC);

    let segments = gdb.monitor("segments");

    assert_eq!(
        segments,
        format!(
            "program:\n  code  0x{code:08x}  8 bytes\n  data  0x{:08x}  12 bytes\n  \
             bss   0x{:08x}  20 bytes\n",
            code + 16, // each hunk is a block with an 8-byte header
            code + 40
        )
    );
    assert!(gdb.monitor("help").starts_with("monitor segments -- "));
    assert!(
        gdb.monitor("nonsense")
            .starts_with("unknown monitor command 'nonsense'")
    );

    gdb.send("k");
    assert_eq!(gdb.finish().0, Some(98));
}

#[test]
fn monitor_segments_lists_a_library_loaded_from_disk() {
    // `fixtures/libcall` opens the library named on its command line and
    // calls it: step to its first call into the library, `jsr -30(a6)`.
    let fixtures = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures");
    let volume = format!("FIX:{fixtures}");
    let mut gdb = Session::start_with(
        &["-V", &volume, "--gdbserver", "0"],
        Path::new(&format!("{fixtures}/libcall")),
        &["FIX:testlib"],
    );
    assert!(
        !gdb.monitor("segments").contains("testlib"),
        "not opened yet"
    );
    for _ in 0..1000 {
        let pc = gdb.register(REG_PC);
        if gdb.request(&format!("m{pc:x},4")) == "4eaeffe2" {
            break;
        }
        assert_eq!(stop_signal(&gdb.request("s")), SIGTRAP);
    }
    // Into the library's vector, then through its jmp into the library's
    // own code.
    assert_eq!(stop_signal(&gdb.request("s")), SIGTRAP);
    assert_eq!(stop_signal(&gdb.request("s")), SIGTRAP);
    let function = gdb.register(REG_PC);

    let segments = gdb.monitor("segments");

    let library = segments
        .split_once("testlib:\n")
        .unwrap_or_else(|| panic!("no library in {segments:?}"))
        .1;
    let mut fields = library.split_whitespace();
    assert_eq!(fields.next(), Some("0"), "its first hunk: {segments:?}");
    let address = fields.next().unwrap().trim_start_matches("0x");
    let address = u32::from_str_radix(address, 16).unwrap();
    let size: u32 = fields.next().unwrap().parse().unwrap();
    assert!(
        (address..address + size).contains(&function),
        "the function at {function:#x} is in the hunk listed: {segments:?}"
    );

    gdb.send("k");
    assert_eq!(gdb.finish().0, Some(98));
}

#[test]
fn an_address_before_the_port_names_the_interface() {
    let dir = TempDir::new("address");
    let program = dir.write("add", &hunk_file(&ADD_PROGRAM, 0, 0));
    let mut gdb = Session::start_with(&["--gdbserver", "127.0.0.1:0"], &program, &[]);

    assert_eq!(stop_signal(&gdb.request("?")), SIGTRAP);
    assert_eq!(gdb.request("D"), "OK");
    assert_eq!(gdb.finish().0, Some(7));

    let out = volamos()
        .args(["--gdbserver", "localhost"])
        .arg(&program)
        .output()
        .expect("run volamos");
    assert_eq!(out.status.code(), Some(2), "a usage error");
}

const NOWAIT: [&str; 3] = ["--gdbserver", "0", "--gdbserver-nowait"];

#[test]
fn without_waiting_a_program_nobody_debugs_runs_to_its_end() {
    let dir = TempDir::new("nowait-exit");
    let program = dir.write("add", &hunk_file(&ADD_PROGRAM, 0, 0));

    let out = volamos()
        .args(NOWAIT)
        .arg(&program)
        .output()
        .expect("run volamos");

    assert_eq!(out.status.code(), Some(7));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.starts_with("volamos: gdbserver: listening on 127.0.0.1:"),
        "{stderr:?}"
    );
    assert_eq!(stderr.lines().count(), 1, "{stderr:?}");
}

#[test]
fn without_waiting_a_violation_nobody_debugs_is_only_reported() {
    let dir = TempDir::new("nowait-violation");
    let program = dir.write("null", &hunk_file(&NULL_READ_PROGRAM, 0, 0));

    let out = volamos()
        .arg("--sanitize-lowmem")
        .args(NOWAIT)
        .arg(&program)
        .output()
        .expect("run volamos");

    assert_eq!(out.status.code(), Some(99));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("volamos: gdbserver: sanitizer:"),
        "no stop: {stderr:?}"
    );
    assert!(
        stderr.contains("sanitizer: 2 site(s), 3 violation(s):"),
        "{stderr:?}"
    );
}

#[test]
fn without_waiting_gdb_comes_and_goes_while_the_program_runs() {
    let dir = TempDir::new("nowait-attach");
    let program = dir.write("count", &hunk_file(&COUNT_PROGRAM, 0, 0));
    let mut gdb = Session::start_with(&NOWAIT, &program, &[]);

    // The connection stops the program, and it is an ordinary session
    // from there: a step runs one instruction.
    assert_eq!(stop_signal(&gdb.request("?")), SIGTRAP);
    let first = gdb.register(REG_D0);
    let pc = gdb.register(REG_PC);
    assert_eq!(stop_signal(&gdb.request("s")), SIGTRAP);
    let stepped = gdb.register(REG_PC);
    assert_ne!(stepped, pc);

    // One gdb at a time: a second one is refused after the grace period
    // for a session that is ending (1 s), and the session continues.
    // Only a lower bound is checked, with a margin below the grace
    // period: a loaded machine makes the refusal later, never earlier.
    let mut second = connect(&gdb.addr);
    second.write_all(b"+").unwrap();
    let asked = std::time::Instant::now();
    assert!(matches!(second.read(&mut [0]), Ok(0) | Err(_)));
    assert!(asked.elapsed() >= Duration::from_millis(500));
    assert_eq!(gdb.register(REG_PC), stepped);

    // Detached, the program runs on, and volamos goes on listening.
    assert_eq!(gdb.request("D"), "OK");

    // Something that connects and leaves without a word (a port scan, a
    // gdb that gave up) does not end the run.
    drop(TcpStream::connect(&gdb.addr).expect("connect to volamos"));

    // gdb again: the same program, further on.
    gdb.reconnect();
    assert_eq!(stop_signal(&gdb.request("?")), SIGTRAP);
    let second = gdb.register(REG_D0);
    assert!(second >= first, "{first} then {second}");

    gdb.send("k");
    let (code, _, stderr) = gdb.finish();
    assert_eq!(code, Some(98));
    assert_eq!(stderr, "volamos: --gdbserver: killed by the debugger\n");
}

#[test]
fn without_waiting_gdb_attaches_to_a_program_that_sleeps_in_library_calls() {
    // Three instructions per fifth of a second: the program stops for
    // gdb when its Delay returns, not when the CPU next counts enough
    // instructions to look, which would be hours away.
    let dir = TempDir::new("nowait-sleep");
    let program = dir.write("sleep", &hunk_file(&SLEEP_PROGRAM, 0, 0));
    let mut gdb = Session::start_with(&NOWAIT, &program, &[]);

    assert_eq!(stop_signal(&gdb.request("?")), SIGTRAP);

    gdb.send("k");
    assert_eq!(gdb.finish().0, Some(98));
}

#[test]
fn without_waiting_a_packet_gdb_resent_before_the_program_stopped_is_answered_once() {
    // gdb resends a packet it has no `+` for, while the program is still
    // in a library call. Only one copy is answered, so the next reply is
    // the one for gdb's next request.
    let dir = TempDir::new("nowait-resent");
    let program = dir.write("sleep", &hunk_file(&SLEEP_PROGRAM, 0, 0));
    let mut gdb = Session::start_with(&NOWAIT, &program, &[]);
    gdb.send("?");
    gdb.send("?");

    assert_eq!(stop_signal(&gdb.receive()), SIGTRAP);
    let offsets = gdb.request("qOffsets");
    assert!(
        offsets.starts_with("Text="),
        "reply to qOffsets: {offsets:?}"
    );

    gdb.send("k");
    assert_eq!(gdb.finish().0, Some(98));
}

#[test]
fn without_waiting_the_program_does_not_stop_for_a_gdb_that_has_gone() {
    // gdb gives up on a program that is blocked in a library call for
    // longer than its timeout, and closes a connection it has already
    // sent on. The program then has nobody to stop for.
    let dir = TempDir::new("nowait-gone");
    let program = dir.write("sleep", &hunk_file(&SLEEP_PROGRAM, 0, 0));
    let mut gdb = Session::start_with(&NOWAIT, &program, &[]);
    gdb.stream.write_all(b"+").unwrap();
    gdb.stream.shutdown(std::net::Shutdown::Both).unwrap();

    // A gdb that stays is served, and no session was started for the
    // other one: it would have ended with an error on stderr.
    gdb.reconnect();
    assert_eq!(stop_signal(&gdb.request("?")), SIGTRAP);
    gdb.send("k");
    let (code, _, stderr) = gdb.finish();
    assert_eq!(code, Some(98));
    assert_eq!(stderr, "volamos: --gdbserver: killed by the debugger\n");
}

#[test]
fn without_waiting_a_connection_that_says_nothing_is_closed_and_the_program_runs_on() {
    let dir = TempDir::new("nowait-silent");
    let program = dir.write("count", &hunk_file(&COUNT_PROGRAM, 0, 0));
    // The connection `start_with` makes, with nothing sent on it.
    let mut gdb = Session::start_with(&NOWAIT, &program, &[]);

    // volamos closes it after waiting for gdb's first byte (2 s). Only
    // a lower bound is checked: a loaded machine makes it later, never
    // earlier.
    let connected = std::time::Instant::now();
    assert_eq!(gdb.stream.read(&mut [0]).expect("the end of the stream"), 0);
    assert!(connected.elapsed() >= Duration::from_secs(1));

    // A client of another protocol is closed too. The close can arrive
    // as a reset, since its request was not read.
    let mut http = connect(&gdb.addr);
    http.write_all(b"GET / HTTP/1.0\r\n\r\n").unwrap();
    assert!(matches!(http.read(&mut [0]), Ok(0) | Err(_)));

    // gdb can still attach.
    gdb.reconnect();
    assert_eq!(stop_signal(&gdb.request("?")), SIGTRAP);
    gdb.send("k");
    let (code, _, _) = gdb.finish();
    assert_eq!(code, Some(98));
}

#[test]
fn without_waiting_the_instruction_limit_ends_the_run_instead_of_waiting_for_gdb() {
    let dir = TempDir::new("nowait-limit");
    let program = dir.write("loop", &hunk_file(&LOOP_PROGRAM, 0, 0));

    let out = volamos()
        .args(NOWAIT)
        .args(["--max-instructions", "1000"])
        .arg(&program)
        .output()
        .expect("run volamos");

    assert_eq!(out.status.code(), Some(97));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("instruction limit reached"), "{stderr:?}");
    assert!(!stderr.contains("waiting for gdb"), "{stderr:?}");
}

#[test]
fn without_waiting_a_failed_run_waits_for_gdb_to_look_at_it() {
    let dir = TempDir::new("nowait-fault");
    let program = dir.write("illegal", &hunk_file(&ILLEGAL_PROGRAM, 0, 0));
    let mut child = volamos()
        .args(NOWAIT)
        .arg(&program)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run volamos");
    let mut stderr = BufReader::new(child.stderr.take().unwrap());
    let mut lines = Vec::new();
    for _ in 0..3 {
        let mut line = String::new();
        stderr.read_line(&mut line).unwrap();
        lines.push(line);
    }
    assert!(lines[0].starts_with("volamos: gdbserver: listening on "));
    assert!(
        lines[1].starts_with("volamos: gdbserver: unexpected CPU stop at "),
        "{lines:?}"
    );
    let addr = lines[2]
        .trim_end()
        .strip_prefix("volamos: gdbserver: waiting for gdb on ")
        .unwrap_or_else(|| panic!("{lines:?}"));

    // A stray connection that closes without sending anything is
    // dropped by the listener: volamos keeps waiting for gdb.
    drop(TcpStream::connect(addr).expect("connect to volamos"));

    // A gdb whose connection is lost mid-session does not end the wait
    // either.
    let mut lost = Session {
        stream: connect(addr),
        addr: addr.to_string(),
        child,
        stderr,
    };
    assert_eq!(lost.register(REG_D0), 5);
    lost.stream.shutdown(std::net::Shutdown::Both).unwrap();
    let mut line = String::new();
    lost.stderr.read_line(&mut line).unwrap();
    assert_eq!(line, lines[2]);
    let mut gdb = lost;
    gdb.reconnect();

    // What is left of the run: the registers as the failure found them,
    // at the instruction that failed.
    assert_eq!(gdb.register(REG_D0), 5);
    let illegal = gdb.register(REG_PC);
    assert_eq!(gdb.request(&format!("m{illegal:x},2")), "4afc");

    // It cannot go on.
    assert_eq!(gdb.request("c"), "X0b");
    let (code, _, rest) = gdb.finish();
    assert_eq!(code, Some(98));
    assert!(rest.contains("unexpected CPU stop"), "{rest:?}");
}

#[test]
fn gdbserver_nowait_needs_gdbserver() {
    let dir = TempDir::new("nowait-alone");
    let program = dir.write("add", &hunk_file(&ADD_PROGRAM, 0, 0));

    let out = volamos()
        .arg("--gdbserver-nowait")
        .arg(&program)
        .output()
        .expect("run volamos");

    assert_eq!(out.status.code(), Some(2), "a usage error");
}

#[test]
fn gdbserver_cannot_be_combined_with_timeout() {
    let dir = TempDir::new("timeout");
    let program = dir.write("add", &hunk_file(&ADD_PROGRAM, 0, 0));

    let out = volamos()
        .args(["--gdbserver", "0", "--timeout", "5"])
        .arg(&program)
        .output()
        .expect("run volamos");

    assert_eq!(out.status.code(), Some(98));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.starts_with("volamos: --gdbserver cannot be combined with --timeout"),
        "{stderr:?}"
    );
}

#[test]
fn the_instruction_limit_stops_a_debugged_program_in_gdb_and_ends_the_run_with_97() {
    let dir = TempDir::new("limit");
    let program = dir.write("loop", &hunk_file(&LOOP_PROGRAM, 0, 0));
    let mut gdb = Session::start_with(
        &["--max-instructions", "1000", "--gdbserver", "0"],
        &program,
        &[],
    );

    // SIGXCPU.
    assert_eq!(stop_signal(&gdb.request("c")), 24);

    let (code, _, stderr) = gdb.finish();
    assert_eq!(code, Some(97));
    assert!(stderr.contains("instruction limit reached"), "{stderr:?}");
}

/// `hex` of the path `qXfer:exec-file:read` reports, which gdb reads
/// with host I/O.
const SYMBOLS_PATH_HEX: &str = "2f766f6c616d6f732f70726f6772616d2e656c66"; // /volamos/program.elf

#[test]
fn a_program_with_line_info_offers_gdb_its_debug_information_as_a_file() {
    let fixtures = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures");
    let mut gdb = Session::start(Path::new(&format!("{fixtures}/linetest")));

    assert!(
        gdb.request("qSupported:multiprocess+")
            .contains("qXfer:exec-file:read+")
    );
    // gdbstub says `m` (more may follow) after any read that returned
    // data, and `l` for the empty read that ends it.
    assert_eq!(
        gdb.request("qXfer:exec-file:read::0,ff"),
        "m/volamos/program.elf",
        "the name that host I/O serves"
    );
    assert_eq!(
        gdb.request("qXfer:exec-file:read::9,ff"),
        "mprogram.elf",
        "the file name can be read from an offset"
    );
    assert_eq!(gdb.request("qXfer:exec-file:read::20,ff"), "l");

    assert_eq!(
        gdb.request("vFile:open:6e6f7065,0,0"),
        "F-1,02",
        "nothing else exists: ENOENT"
    );
    let opened = gdb.request(&format!("vFile:open:{SYMBOLS_PATH_HEX},0,0"));
    let fd: u32 = opened
        .strip_prefix('F')
        .expect("an F reply")
        .parse()
        .unwrap();
    // ELF magic, 32-bit big-endian version 1; ET_EXEC, EM_68K.
    assert_eq!(gdb.request(&format!("vFile:pread:{fd},4,0")), "F04;\x7fELF");
    assert_eq!(
        gdb.request(&format!("vFile:pread:{fd},4,10")),
        "F04;\0\x02\0\x04"
    );
    assert_eq!(
        gdb.request(&format!("vFile:pread:{fd},4,99999999")),
        "F00;",
        "past the end"
    );
    assert!(
        gdb.request(&format!("vFile:fstat:{fd}"))
            .starts_with("F40;")
    );
    // Opened twice, closed once: still there until the last close.
    assert_eq!(
        gdb.request(&format!("vFile:open:{SYMBOLS_PATH_HEX},0,0")),
        opened
    );
    assert_eq!(gdb.request(&format!("vFile:close:{fd}")), "F0");
    assert_eq!(gdb.request(&format!("vFile:pread:{fd},4,0")), "F04;\x7fELF");
    assert_eq!(gdb.request(&format!("vFile:close:{fd}")), "F0");
    assert_eq!(
        gdb.request(&format!("vFile:pread:{fd},4,0")),
        "F-1,09",
        "closed: EBADF"
    );
    // Opening to write (O_WRONLY is 1) is refused: the file is read-only.
    assert_eq!(
        gdb.request(&format!("vFile:open:{SYMBOLS_PATH_HEX},1,0")),
        "F-1,1e"
    );
    assert_eq!(
        gdb.request("vFile:pread:63,4,0"),
        "F-1,09",
        "a descriptor never opened: EBADF"
    );

    gdb.send("k");
    gdb.finish();
}

#[test]
fn a_program_without_line_info_offers_gdb_no_file() {
    let dir = TempDir::new("nolines");
    let mut gdb = Session::start(&dir.write("plain", &hunk_file(&ADD_PROGRAM, 0, 0)));

    assert!(
        !gdb.request("qSupported:multiprocess+")
            .contains("exec-file")
    );
    assert_eq!(gdb.request("qXfer:exec-file:read::0,ff"), "");
    assert_eq!(
        gdb.request(&format!("vFile:open:{SYMBOLS_PATH_HEX},0,0")),
        ""
    );

    gdb.send("k");
    gdb.finish();
}

#[test]
fn the_code_hunks_after_the_first_are_libraries_for_gdb_to_load_where_they_are() {
    let fixtures = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures");
    let mut gdb = Session::start(Path::new(&format!("{fixtures}/multihunk")));

    assert!(
        gdb.request("qSupported:multiprocess+")
            .contains("qXfer:libraries:read+")
    );
    // Where the hunks were loaded, from `monitor segments`.
    let segments = gdb.monitor("segments");
    let addresses: Vec<u32> = segments
        .lines()
        .filter_map(|l| l.trim().strip_prefix("code  0x"))
        .map(|l| u32::from_str_radix(&l[..8], 16).unwrap())
        .collect();
    assert_eq!(addresses.len(), 2, "{segments}");

    // The first hunk's address is the text offset; and with no data hunk, the
    // data offset is the same, as gdb takes a data offset of 0 beside it for
    // "not relocated".
    assert_eq!(
        gdb.request("qOffsets"),
        format!("Text={0:x};Data={0:x};Bss={0:x}", addresses[0])
    );

    // The second hunk is a library, at its address.
    let list = gdb.request("qXfer:libraries:read::0,fff");
    assert!(list.starts_with("m<library-list"), "{list}");
    assert!(
        list.contains(&format!(
            "<library name=\"/volamos/hunk1.elf\"><section address=\"0x{:x}\"/></library>",
            addresses[1]
        )),
        "{list}"
    );
    assert!(
        !list.contains("program.elf"),
        "the first is the program's file"
    );

    // Both files can be read, at once, each by its own descriptor.
    let program = gdb.request("vFile:open:2f766f6c616d6f732f70726f6772616d2e656c66,0,0");
    let hunk1 = gdb.request("vFile:open:2f766f6c616d6f732f68756e6b312e656c66,0,0");
    assert_eq!((program.as_str(), hunk1.as_str()), ("F07", "F08"));
    assert_eq!(gdb.request("vFile:pread:7,4,0"), "F04;\x7fELF");
    assert_eq!(gdb.request("vFile:pread:8,4,0"), "F04;\x7fELF");
    assert_eq!(gdb.request("vFile:close:7"), "F0");
    assert_eq!(
        gdb.request("vFile:pread:8,4,0"),
        "F04;\x7fELF",
        "the other is still open"
    );
    assert_eq!(gdb.request("vFile:pread:7,4,0"), "F-1,09");
    assert_eq!(gdb.request("vFile:close:8"), "F0");

    gdb.send("k");
    gdb.finish();
}

#[test]
fn a_program_with_one_code_hunk_has_no_libraries() {
    let fixtures = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures");
    let mut gdb = Session::start(Path::new(&format!("{fixtures}/linetest")));

    assert!(
        !gdb.request("qSupported:multiprocess+")
            .contains("libraries")
    );
    assert_eq!(gdb.request("qXfer:libraries:read::0,fff"), "");

    gdb.send("k");
    gdb.finish();
}
