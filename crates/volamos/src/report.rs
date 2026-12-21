//! `--report-json FILE`: a machine-readable report of a run, written once
//! at exit (issue #458).
//!
//! The end-of-run reports -- sanitizer violations, `--stack-report`, the
//! `--clock-mhz` totals, the `volamos: ...` diagnostic of an exit-98 run --
//! are prose on stderr, mixed with the guest's own stderr and free to change
//! wording between releases. A harness that wants the numbers writes this
//! file instead. The text output is unchanged and still printed.
//!
//! ## What the file holds
//!
//! One JSON object, [`SCHEMA_VERSION`] first so a reader can refuse a format
//! it does not know. The sections are `outcome` (how the run ended),
//! `config` (what it ran with, so a report describes itself), and the
//! optional `sanitizer`, `stack` and `clock`, each `null` when the flag
//! behind it was not given. `userdocs/CLI-Reference.md` has the full field
//! list.
//!
//! ## When it is written
//!
//! Whatever way the run ends once the command line has been understood:
//!
//! - **Normally**, or with an error, by `main`, after `run` returns: the
//!   outcome says which (`normal`, `sanitizer`, `limit`, `runtime_error`,
//!   `config_error`), and every section the run got as far as filling is
//!   there.
//! - **When the process is ended from outside**: a second Ctrl-C, `SIGTERM`,
//!   or `--timeout` ending a guest blocked in a host call. That path ends
//!   with `_exit` and never returns to `main`, so
//!   [`volamos_core::exectask::register_exit_hook`] runs [`write_forced`]
//!   first. The guest is still running then and its runtime is not ours to
//!   read, so such a report has `outcome` and `config` only: the sections
//!   that need the runtime are `null`.
//!
//! A report is a best effort and never changes the run's exit status: if the
//! file cannot be written, that is a note on stderr and nothing more.
//!
//! No JSON library: this crate has none, the output is a few dozen lines of
//! escaping and indentation, and a reader on the other side is a harness
//! that already has one.

use std::path::PathBuf;
use std::sync::Mutex;

/// The format's version, the first field of the file. Bumped when a field
/// changes meaning or goes away; a field that is only added keeps it.
pub const SCHEMA_VERSION: u32 = 1;

/// A JSON value, built by the report code and rendered by [`Json::render`].
#[derive(Debug, Clone, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    Int(i64),
    UInt(u64),
    /// A number with a fraction. Not finite means `null`: JSON has no
    /// spelling for NaN or infinity.
    Float(f64),
    Str(String),
    Array(Vec<Json>),
    /// Fields in the order given, which is the order the file lists them.
    Object(Vec<(String, Json)>),
}

impl Json {
    /// An object from `(name, value)` pairs.
    pub fn object<const N: usize>(fields: [(&str, Json); N]) -> Json {
        Json::Object(
            fields
                .into_iter()
                .map(|(name, value)| (name.to_string(), value))
                .collect(),
        )
    }

    pub fn str(text: impl Into<String>) -> Json {
        Json::Str(text.into())
    }

    /// `None` is `null`.
    pub fn opt<T>(value: Option<T>, make: impl FnOnce(T) -> Json) -> Json {
        value.map_or(Json::Null, make)
    }

    /// The text of the value, indented two spaces a level and ending in a
    /// newline when it is the whole file.
    pub fn render(&self) -> String {
        let mut out = String::new();
        self.write(&mut out, 0);
        out.push('\n');
        out
    }

    fn write(&self, out: &mut String, depth: usize) {
        match self {
            Json::Null => out.push_str("null"),
            Json::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Json::Int(n) => out.push_str(&n.to_string()),
            Json::UInt(n) => out.push_str(&n.to_string()),
            Json::Float(x) if x.is_finite() => {
                // `Display` for a float is the shortest text that reads
                // back the same, and never uses an exponent; one that is
                // whole still gets its ".0" so a reader keeps the type.
                let text = x.to_string();
                out.push_str(&text);
                if !text.contains('.') {
                    out.push_str(".0");
                }
            }
            Json::Float(_) => out.push_str("null"),
            Json::Str(s) => write_string(out, s),
            Json::Array(items) if items.is_empty() => out.push_str("[]"),
            Json::Array(items) => {
                out.push_str("[\n");
                for (i, item) in items.iter().enumerate() {
                    indent(out, depth + 1);
                    item.write(out, depth + 1);
                    out.push_str(if i + 1 < items.len() { ",\n" } else { "\n" });
                }
                indent(out, depth);
                out.push(']');
            }
            Json::Object(fields) if fields.is_empty() => out.push_str("{}"),
            Json::Object(fields) => {
                out.push_str("{\n");
                for (i, (name, value)) in fields.iter().enumerate() {
                    indent(out, depth + 1);
                    write_string(out, name);
                    out.push_str(": ");
                    value.write(out, depth + 1);
                    out.push_str(if i + 1 < fields.len() { ",\n" } else { "\n" });
                }
                indent(out, depth);
                out.push('}');
            }
        }
    }
}

fn indent(out: &mut String, depth: usize) {
    for _ in 0..depth {
        out.push_str("  ");
    }
}

/// A JSON string: quoted, with `"` `\` and every control character
/// escaped. Other text, non-ASCII included, goes through as UTF-8.
fn write_string(out: &mut String, text: &str) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if u32::from(c) < 0x20 => out.push_str(&format!("\\u{:04x}", u32::from(c))),
            c => out.push(c),
        }
    }
    out.push('"');
}

/// How a run ended.
#[derive(Debug, Clone, PartialEq)]
pub enum Reason {
    /// The guest ran to its end; its own status is the run's.
    Normal,
    /// `--sanitize` reported violations, and the status became 99.
    Sanitizer,
    /// `--timeout` or `--max-instructions` stopped it, status 97.
    Limit,
    /// The guest called `ColdReboot`, which ended the run with status 0, as a
    /// reset ends everything on a real machine.
    ColdReboot,
    /// volamos could not carry the run through (status 98); the message is
    /// the `volamos: ...` line printed to stderr.
    RuntimeError(String),
    /// The command line or a config file was refused (status 98).
    ConfigError(String),
    /// The process was ended from outside: a signal, or a guest blocked
    /// where `--timeout` could not reach it.
    Forced,
}

impl Reason {
    fn name(&self) -> &'static str {
        match self {
            Reason::Normal => "normal",
            Reason::Sanitizer => "sanitizer",
            Reason::Limit => "limit",
            Reason::ColdReboot => "cold_reboot",
            Reason::RuntimeError(_) => "runtime_error",
            Reason::ConfigError(_) => "config_error",
            Reason::Forced => "forced",
        }
    }

    fn message(&self) -> Option<&str> {
        match self {
            Reason::RuntimeError(m) | Reason::ConfigError(m) => Some(m),
            _ => None,
        }
    }
}

/// What a run has told the report so far.
#[derive(Default)]
struct State {
    path: Option<PathBuf>,
    config: Option<Json>,
    sanitizer: Option<Json>,
    stack: Option<Json>,
    clock: Option<Json>,
    audio: Option<Json>,
    /// The guest's own return value, before 97/99 replaced it.
    guest_exit: Option<i32>,
    /// What `run` found the run to be, if it got that far.
    reason: Option<Reason>,
    /// What the reason has to say beyond its name: where a limit stopped
    /// the run, or which call or instruction ended it.
    detail: Option<Json>,
    /// When the report began, for the run's wall time.
    started: Option<std::time::Instant>,
    /// The final report has been written, and a forced exit that follows
    /// must not replace it with a poorer one.
    written: bool,
}

static STATE: Mutex<State> = Mutex::new(State {
    path: None,
    config: None,
    sanitizer: None,
    stack: None,
    clock: None,
    audio: None,
    guest_exit: None,
    reason: None,
    detail: None,
    started: None,
    written: false,
});

fn state() -> std::sync::MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Starts the report: `path` is where it goes and `config` describes the
/// run. Also arranges for it to be written if the process is forced to
/// exit. A no-op for a run without `--report-json`, which never calls it.
pub fn begin(path: PathBuf, config: Json) {
    {
        let mut st = state();
        st.path = Some(path);
        st.config = Some(config);
        // The first call is the earliest moment the run is known to be
        // under way: `begin_bare` runs before the config files are read.
        st.started.get_or_insert_with(std::time::Instant::now);
    }
    volamos_core::exectask::register_exit_hook(write_forced);
}

/// Starts a report for a run that was refused before it had a
/// configuration (a bad config file, say).
pub fn begin_bare(path: PathBuf) {
    begin(path, Json::Null);
}

/// Whether `--report-json` was given.
pub fn active() -> bool {
    state().path.is_some()
}

/// The sections that need the runtime, filled at the end of the run.
pub fn set_sections(sanitizer: Json, stack: Json, clock: Json) {
    let mut st = state();
    st.sanitizer = Some(sanitizer);
    st.stack = Some(stack);
    st.clock = Some(clock);
}

/// `--audio-wav`'s section of the report (`null` without the flag).
pub fn set_audio(audio: Json) {
    state().audio = Some(audio);
}

/// The guest's own return value and what became of the run, noted by `run`
/// just before it picks the exit status.
pub fn set_outcome(guest_exit: Option<i32>, reason: Reason) {
    let mut st = state();
    st.guest_exit = guest_exit;
    st.reason = Some(reason);
}

/// What a run's end says beyond its reason (see [`State::detail`]): where
/// `--timeout` or `--max-instructions` stopped it, or what ended it.
pub fn set_detail(detail: Json) {
    state().detail = Some(detail);
}

fn document(st: &State, reason: &Reason, exit_code: i32) -> Json {
    let guest_exit = match reason {
        // The guest's value only means something when it got to return one.
        Reason::RuntimeError(_) | Reason::ConfigError(_) | Reason::Forced => None,
        _ => st.guest_exit,
    };
    let section = |value: &Option<Json>| value.clone().unwrap_or(Json::Null);
    Json::object([
        ("schema_version", Json::UInt(u64::from(SCHEMA_VERSION))),
        ("volamos_version", Json::str(env!("CARGO_PKG_VERSION"))),
        (
            "outcome",
            Json::object([
                ("reason", Json::str(reason.name())),
                ("message", Json::opt(reason.message(), Json::str)),
                ("exit_code", Json::Int(i64::from(exit_code))),
                (
                    "guest_exit_code",
                    Json::opt(guest_exit, |c| Json::Int(i64::from(c))),
                ),
                // Only a run that ended in a way that has more to say.
                ("detail", section(&st.detail)),
                // Host time since the run began, apart from the emulated
                // time of `clock`.
                (
                    "wall_seconds",
                    Json::opt(st.started, |t| Json::Float(t.elapsed().as_secs_f64())),
                ),
            ]),
        ),
        ("config", section(&st.config)),
        ("sanitizer", section(&st.sanitizer)),
        ("stack", section(&st.stack)),
        ("clock", section(&st.clock)),
        ("audio", section(&st.audio)),
    ])
}

fn write_to(path: &std::path::Path, doc: &Json) {
    if let Err(e) = std::fs::write(path, doc.render()) {
        eprintln!("volamos: --report-json {}: {e}", path.display());
    }
}

/// Writes the report for a run that ended in `main`: `exit_code` is the
/// status the process is about to exit with, and `error` the diagnostic of
/// a run that failed (`None` for one that ended with a status).
pub fn write_final(exit_code: i32, error: Option<String>) {
    let mut st = state();
    let Some(path) = st.path.clone() else { return };
    let reason = match (error, st.reason.clone()) {
        (Some(message), previous) => {
            // An error after the run had already found it ended another
            // way: what that way recorded no longer describes the run.
            if previous.is_some() {
                st.detail = None;
            }
            Reason::RuntimeError(message)
        }
        (None, Some(reason)) => reason,
        (None, None) => Reason::Normal,
    };
    write_to(&path, &document(&st, &reason, exit_code));
    st.written = true;
}

/// Writes the report of a run refused before it started, with the
/// diagnostic printed for it.
pub fn write_config_error(exit_code: i32, message: String) {
    let mut st = state();
    let Some(path) = st.path.clone() else { return };
    write_to(
        &path,
        &document(&st, &Reason::ConfigError(message), exit_code),
    );
    st.written = true;
}

/// The exit hook: the process is being ended with `exit_code` while the
/// run is still going, so only what was known before it started is there.
/// The lock is held only for a moment at a time by `main`'s own report
/// calls, so it is waited for briefly -- long enough that a signal landing
/// in one of them still gets its report, short enough that a lock that
/// never comes free cannot keep the process from ending. A final report
/// that is already written is left alone: it says more.
fn write_forced(exit_code: i32) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(250);
    let st = loop {
        match STATE.try_lock() {
            Ok(guard) => break guard,
            Err(std::sync::TryLockError::Poisoned(e)) => break e.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                if std::time::Instant::now() >= deadline {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        }
    };
    if st.written {
        return;
    }
    let Some(path) = st.path.clone() else { return };
    write_to(&path, &document(&st, &Reason::Forced, exit_code));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scalars_render_as_json() {
        assert_eq!(Json::Null.render(), "null\n");
        assert_eq!(Json::Bool(true).render(), "true\n");
        assert_eq!(Json::Int(-3).render(), "-3\n");
        assert_eq!(Json::UInt(u64::MAX).render(), "18446744073709551615\n");
        assert_eq!(Json::Float(1.5).render(), "1.5\n");
        assert_eq!(Json::Float(2.0).render(), "2.0\n");
        assert_eq!(Json::Float(0.000001).render(), "0.000001\n");
    }

    #[test]
    fn a_float_json_cannot_spell_is_null() {
        assert_eq!(Json::Float(f64::NAN).render(), "null\n");
        assert_eq!(Json::Float(f64::INFINITY).render(), "null\n");
    }

    #[test]
    fn strings_are_escaped() {
        let json = Json::str("a\"b\\c\nd\te\u{1}f é");
        assert_eq!(json.render(), "\"a\\\"b\\\\c\\nd\\te\\u0001f é\"\n");
    }

    #[test]
    fn objects_and_arrays_nest_with_two_space_indentation() {
        let json = Json::object([
            ("a", Json::UInt(1)),
            ("b", Json::Array(vec![Json::UInt(2), Json::Null])),
            ("c", Json::object([("d", Json::Bool(false))])),
            ("e", Json::Array(Vec::new())),
            ("f", Json::Object(Vec::new())),
        ]);
        assert_eq!(
            json.render(),
            "{\n  \"a\": 1,\n  \"b\": [\n    2,\n    null\n  ],\n  \"c\": {\n    \"d\": false\n  },\n  \"e\": [],\n  \"f\": {}\n}\n"
        );
    }

    #[test]
    fn the_document_leads_with_the_schema_version_and_names_the_reason() {
        let st = State {
            guest_exit: Some(5),
            ..State::default()
        };
        let doc = document(&st, &Reason::Sanitizer, 99);
        let text = doc.render();
        assert!(text.starts_with("{\n  \"schema_version\": 1,\n"), "{text}");
        assert!(text.contains("\"reason\": \"sanitizer\""), "{text}");
        assert!(text.contains("\"exit_code\": 99"), "{text}");
        assert!(text.contains("\"guest_exit_code\": 5"), "{text}");
        assert!(text.contains("\"sanitizer\": null"), "{text}");
    }

    #[test]
    fn a_failed_run_has_no_guest_exit_code_and_carries_the_message() {
        let st = State {
            guest_exit: Some(5),
            ..State::default()
        };
        let doc = document(&st, &Reason::RuntimeError("boom".to_string()), 98);
        let text = doc.render();
        assert!(text.contains("\"guest_exit_code\": null"), "{text}");
        assert!(text.contains("\"message\": \"boom\""), "{text}");
    }
}
