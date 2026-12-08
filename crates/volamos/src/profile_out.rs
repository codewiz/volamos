//! `--profile FILE` and `--coverage FILE` output (issue #456): turns what
//! [`volamos_core::profile::Profiler`] recorded -- costs by instruction
//! address, and calls by entry address -- into names and source lines, and
//! writes it in a format existing viewers read.
//!
//! - **`--profile FILE`** writes a [callgrind] file (read by `kcachegrind`,
//!   `qcachegrind`, `callgrind_annotate` and others): self cost per function
//!   and source line, and the call graph with inclusive cost. A table of the
//!   heaviest functions goes to stderr too.
//! - **`--coverage FILE`** writes [lcov] `.info`: for each source file the
//!   `LINE` debug info names, how many times each line's code was entered,
//!   zero for the lines that never ran.
//!
//! [callgrind]: https://valgrind.org/docs/manual/cl-format.html
//! [lcov]: https://github.com/linux-test-project/lcov
//!
//! # Names
//!
//! A function is the stretch of code from one *boundary* to the next, where
//! the boundaries are the program's `HUNK_SYMBOL` entries and every address
//! the profile saw a call go to. A symbol names it; a boundary that is only
//! a call target, in a hunk with no symbol before it, is `hunk<N>+0x<off>`,
//! so a binary with no debug hunks at all can still be profiled by hunk and
//! offset. The program's start counts as a boundary. Functions with the
//! same name -- a symbol and a call target inside it -- are one.
//!
//! # Cycles
//!
//! Under `--clock-mhz` every cost has cycles as well as instructions, and
//! both are written; without it only instructions are counted, and that is
//! all the report says. Time inside the library handlers is not in either,
//! since they run in no emulated time; the table lists how many calls each
//! served, as the `--clock-mhz` exit report does.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

use volamos_core::loader::{HunkFile, LoadResult};
use volamos_core::profile::{Cost, Profiler};

/// What the loader knows about one hunk, decoded once.
struct HunkInfo {
    /// Where the hunk was loaded.
    base: u32,
    size: u32,
    /// `(name, absolute address)`, ascending.
    symbols: Vec<(String, u32)>,
    /// `(file, line, absolute address)`, ascending by address.
    lines: Vec<(String, u32, u32)>,
}

/// Maps guest addresses to function names and source lines.
pub struct Resolver {
    hunks: Vec<HunkInfo>,
    /// Every function start, ascending, with the hunk it is in.
    boundaries: Vec<u32>,
}

impl Resolver {
    /// A resolver for a program loaded as `load` from `file`, with
    /// `entries` -- the addresses its calls went to -- as further function
    /// starts.
    pub fn new(file: &HunkFile, load: &LoadResult, entries: impl Iterator<Item = u32>) -> Self {
        let hunks: Vec<HunkInfo> = file
            .hunks
            .iter()
            .zip(&load.hunk_addrs)
            .map(|(hunk, &base)| HunkInfo {
                base,
                size: hunk.reserved_size as u32,
                symbols: hunk
                    .symbol_table()
                    .entries()
                    .iter()
                    .map(|(name, value)| (name.clone(), base + value))
                    .collect(),
                lines: hunk
                    .line_info()
                    .entries()
                    .map(|(file, line, offset)| (file.to_string(), line, base + offset))
                    .collect(),
            })
            .collect();
        let mut boundaries: Vec<u32> = hunks
            .iter()
            .flat_map(|h| h.symbols.iter().map(|(_, addr)| *addr))
            .chain(entries)
            .collect();
        boundaries.sort_unstable();
        boundaries.dedup();
        Self { hunks, boundaries }
    }

    fn hunk_of(&self, addr: u32) -> Option<(usize, &HunkInfo)> {
        self.hunks
            .iter()
            .enumerate()
            .find(|(_, h)| addr >= h.base && addr - h.base < h.size)
    }

    /// The start of the function `addr` is in: the greatest boundary at or
    /// below it, in the same hunk; or the hunk's start.
    pub fn function_start(&self, addr: u32) -> u32 {
        let Some((_, hunk)) = self.hunk_of(addr) else {
            return addr;
        };
        let i = self.boundaries.partition_point(|&b| b <= addr);
        match i.checked_sub(1).map(|i| self.boundaries[i]) {
            Some(b) if b >= hunk.base => b,
            _ => hunk.base,
        }
    }

    /// The name of the function that starts at `start`.
    pub fn name(&self, start: u32) -> String {
        let Some((index, hunk)) = self.hunk_of(start) else {
            return format!("{start:#010x}");
        };
        // The nearest symbol at or before the address, in this hunk.
        let i = hunk.symbols.partition_point(|(_, a)| *a <= start);
        match i.checked_sub(1).map(|i| &hunk.symbols[i]) {
            Some((name, a)) if *a == start => name.clone(),
            Some((name, a)) => format!("{name}+{:#x}", start - a),
            None => format!("hunk{index}+{:#x}", start - hunk.base),
        }
    }

    /// The source file and line of the code at `addr`, if the `LINE`
    /// info covers it.
    pub fn line(&self, addr: u32) -> Option<(&str, u32)> {
        let (_, hunk) = self.hunk_of(addr)?;
        let i = hunk.lines.partition_point(|(_, _, a)| *a <= addr);
        let (file, line, _) = hunk.lines.get(i.checked_sub(1)?)?;
        Some((file.as_str(), *line))
    }
}

/// How a cost is written: instructions alone, or with cycles.
#[derive(Clone, Copy)]
struct Events {
    cycles: bool,
}

impl Events {
    fn header(self) -> &'static str {
        if self.cycles {
            "Instructions Cycles"
        } else {
            "Instructions"
        }
    }

    fn write(self, out: &mut String, cost: Cost) {
        let _ = write!(out, "{}", cost.instructions);
        if self.cycles {
            let _ = write!(out, " {}", cost.cycles);
        }
    }
}

/// A function's totals in a profile.
#[derive(Default, Clone, Copy)]
struct Row {
    own: Cost,
    inclusive: Cost,
    calls: u64,
}

/// Self cost per `(function start, file, line)`, with `file` `None` and
/// `line` 0 where there is no `LINE` info.
type SelfCosts = BTreeMap<(u32, Option<String>, u32), Cost>;

/// The self-cost lines of each `(function start, file)` block of the
/// callgrind file: `(line, cost)`.
type Blocks = BTreeMap<(u32, Option<String>), Vec<(u32, Cost)>>;

/// Everything [`callgrind`] and the table need, worked out once.
struct Report {
    rows: BTreeMap<u32, Row>,
    own: SelfCosts,
    /// `(caller start, callee start, line of the call)` to the edge's
    /// calls and cost; the line is 0 where there is no `LINE` info.
    edges: BTreeMap<(u32, u32, u32), volamos_core::profile::Edge>,
    events: Events,
}

fn analyse(profiler: &Profiler, resolver: &Resolver) -> Report {
    let events = Events {
        cycles: profiler.total().cycles > 0,
    };
    let mut rows: BTreeMap<u32, Row> = BTreeMap::new();
    let mut own = SelfCosts::new();
    for (&pc, &cost) in profiler.by_pc() {
        let start = resolver.function_start(pc);
        let row = rows.entry(start).or_default();
        row.own.instructions += cost.instructions;
        row.own.cycles += cost.cycles;
        let (file, line) = match resolver.line(pc) {
            Some((file, line)) => (Some(file.to_string()), line),
            None => (None, 0),
        };
        let entry = own.entry((start, file, line)).or_default();
        entry.instructions += cost.instructions;
        entry.cycles += cost.cycles;
    }
    for (&entry, function) in profiler.functions() {
        let start = resolver.function_start(entry);
        let row = rows.entry(start).or_default();
        row.calls += function.calls;
        row.inclusive.instructions += function.inclusive.instructions;
        row.inclusive.cycles += function.inclusive.cycles;
    }
    // The program's own start is also entered once, by the system, and that
    // outermost activation takes the whole run: it is the function's
    // inclusive cost, recursion or not.
    let root = resolver.function_start(profiler.root());
    let row = rows.entry(root).or_default();
    row.calls += 1;
    row.inclusive = profiler.total();
    let mut edges: BTreeMap<(u32, u32, u32), volamos_core::profile::Edge> = BTreeMap::new();
    for (&(caller, site, callee), edge) in profiler.edges() {
        let key = (
            resolver.function_start(caller),
            resolver.function_start(callee),
            resolver.line(site).map_or(0, |(_, line)| line),
        );
        let merged = edges.entry(key).or_default();
        merged.calls += edge.calls;
        merged.inclusive.instructions += edge.inclusive.instructions;
        merged.inclusive.cycles += edge.inclusive.cycles;
    }
    Report {
        rows,
        own,
        edges,
        events,
    }
}

/// The file a function is in, for callgrind's `fl=`: the file of its first
/// line, or `???`.
fn function_file(resolver: &Resolver, start: u32) -> String {
    resolver
        .line(start)
        .map_or_else(|| "???".to_string(), |(file, _)| file.to_string())
}

/// The callgrind text for a profile of `command`.
pub fn callgrind(profiler: &Profiler, resolver: &Resolver, command: &str) -> String {
    let report = analyse(profiler, resolver);
    let mut out = String::new();
    let _ = writeln!(out, "# callgrind format");
    let _ = writeln!(out, "version: 1");
    let _ = writeln!(out, "creator: volamos {}", env!("CARGO_PKG_VERSION"));
    let _ = writeln!(out, "cmd: {command}");
    let _ = writeln!(out, "positions: line");
    let _ = writeln!(out, "events: {}", report.events.header());
    out.push_str("summary: ");
    report.events.write(&mut out, profiler.total());
    out.push('\n');

    // One block per (function, file): its self cost lines, then its calls.
    let mut blocks: Blocks = BTreeMap::new();
    for ((start, file, line), cost) in &report.own {
        blocks
            .entry((*start, file.clone()))
            .or_default()
            .push((*line, *cost));
    }
    // A function that only calls (no self cost recorded) still needs a block.
    for (caller, _, _) in report.edges.keys() {
        if !blocks.keys().any(|(start, _)| start == caller) {
            blocks.entry((*caller, None)).or_default();
        }
    }
    let mut calls_written: std::collections::HashSet<u32> = std::collections::HashSet::new();
    for ((start, file), lines) in &blocks {
        let _ = writeln!(
            out,
            "\nfl={}",
            file.clone()
                .unwrap_or_else(|| function_file(resolver, *start))
        );
        let _ = writeln!(out, "fn={}", resolver.name(*start));
        for (line, cost) in lines {
            let _ = write!(out, "{line} ");
            report.events.write(&mut out, *cost);
            out.push('\n');
        }
        // The calls go in the function's first block only.
        if calls_written.insert(*start) {
            for ((caller, callee, site_line), edge) in &report.edges {
                if caller != start {
                    continue;
                }
                let _ = writeln!(out, "cfl={}", function_file(resolver, *callee));
                let _ = writeln!(out, "cfn={}", resolver.name(*callee));
                let target_line = resolver.line(*callee).map_or(0, |(_, line)| line);
                let _ = writeln!(out, "calls={} {target_line}", edge.calls);
                // The line the call was made from, so a viewer can show which
                // line of the caller the cost belongs to.
                let _ = write!(out, "{site_line} ");
                report.events.write(&mut out, edge.inclusive);
                out.push('\n');
            }
        }
    }
    out
}

/// How many functions the stderr table lists.
const TABLE_ROWS: usize = 15;

/// The table of the heaviest functions that goes to stderr, and the
/// library calls beside it.
pub fn table(profiler: &Profiler, resolver: &Resolver, library_calls: &[(String, u64)]) -> String {
    let report = analyse(profiler, resolver);
    let by_cycles = report.events.cycles;
    let weight = |c: Cost| if by_cycles { c.cycles } else { c.instructions };
    let total = weight(profiler.total()).max(1);
    let unit = if by_cycles { "cycles" } else { "instructions" };
    let mut rows: Vec<(&u32, &Row)> = report.rows.iter().collect();
    rows.sort_by(|a, b| {
        weight(b.1.own)
            .cmp(&weight(a.1.own))
            .then_with(|| a.0.cmp(b.0))
    });
    let mut out = String::new();
    let _ = writeln!(
        out,
        "volamos: profile: {} instructions{}, by function ({unit}):",
        profiler.total().instructions,
        if by_cycles {
            format!(", {} cycles", profiler.total().cycles)
        } else {
            String::new()
        }
    );
    let _ = writeln!(
        out,
        "volamos:   {:>6} {:>12} {:>12} {:>8}  function",
        "self%", "self", "inclusive", "calls"
    );
    for (start, row) in rows.iter().take(TABLE_ROWS) {
        let _ = writeln!(
            out,
            "volamos:   {:>5.1}% {:>12} {:>12} {:>8}  {}",
            100.0 * weight(row.own) as f64 / total as f64,
            weight(row.own),
            weight(row.inclusive),
            row.calls,
            resolver.name(**start)
        );
    }
    if rows.len() > TABLE_ROWS {
        let _ = writeln!(out, "volamos:   ... and {} more", rows.len() - TABLE_ROWS);
    }
    if !library_calls.is_empty() {
        let calls: u64 = library_calls.iter().map(|(_, n)| n).sum();
        let top = library_calls
            .iter()
            .take(5)
            .map(|(name, n)| format!("{name} x{n}"))
            .collect::<Vec<_>>()
            .join(", ");
        let _ = writeln!(
            out,
            "volamos: {calls} library calls, in no emulated time: {top}{}",
            if library_calls.len() > 5 {
                format!(", and {} more", library_calls.len() - 5)
            } else {
                String::new()
            }
        );
    }
    out
}

/// The lcov `.info` text for what the program ran: every line of the
/// `LINE` info, with how many times its code was entered. Empty when the
/// program has no `LINE` info at all.
pub fn lcov(profiler: &Profiler, file: &HunkFile, load: &LoadResult) -> String {
    // `(file, line)` to the times entered, summed over the line's pieces of
    // code (a line can have several: a loop's test and its body).
    let mut lines: BTreeMap<String, BTreeMap<u32, u64>> = BTreeMap::new();
    for (hunk, &base) in file.hunks.iter().zip(&load.hunk_addrs) {
        for (source, line, offset) in hunk.line_info().entries() {
            let hits = profiler
                .by_pc()
                .get(&(base + offset))
                .map_or(0, |c| c.instructions);
            *lines
                .entry(source.to_string())
                .or_default()
                .entry(line)
                .or_default() += hits;
        }
    }
    let mut out = String::new();
    for (source, lines) in &lines {
        let _ = writeln!(out, "TN:");
        let _ = writeln!(out, "SF:{source}");
        for (line, hits) in lines {
            let _ = writeln!(out, "DA:{line},{hits}");
        }
        let _ = writeln!(out, "LF:{}", lines.len());
        let _ = writeln!(out, "LH:{}", lines.values().filter(|&&h| h > 0).count());
        let _ = writeln!(out, "end_of_record");
    }
    out
}

/// Writes `text` to `path`, as a note on stderr if it cannot be: a report
/// is not worth failing the run for.
pub fn write(flag: &str, path: &Path, text: &str) {
    if let Err(e) = std::fs::write(path, text) {
        eprintln!("volamos: {flag} {}: {e}", path.display());
    }
}

/// Function starts that calls went to, for [`Resolver::new`].
pub fn entries(profiler: &Profiler) -> impl Iterator<Item = u32> + '_ {
    profiler
        .functions()
        .keys()
        .copied()
        .chain(std::iter::once(profiler.root()))
}
