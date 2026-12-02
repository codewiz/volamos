//! Reader for the map file SAS/C's `slink` writes (`MAP file H`), for the
//! places it puts each module's data and BSS (issue #493).
//!
//! The `SRC6` debug block gives a file-scope variable's offset in its
//! *module's* data or BSS, and nothing says where the linker put the module's
//! data and BSS in the executable: the base is recovered from the symbol of an
//! exported variable of the module, so a module with none of a kind (a lone
//! `static int zeroed;`) has no base for it. The map's *hunk section* lists
//! every module's code, data and BSS with the offset of each in its hunk, which
//! is the base.
//!
//! The section, as slink 6.58 writes it (the columns are fixed width, and a
//! long name is cut off at the width of its column; hex numbers have no `0x`):
//!
//! ```text
//!  num hunk         size filename         punit    type         base  alv     size
//!    0 text          5a8 LIB:c.o          c        code            0    0      2a0
//!                        a.o              a.c      code          2a0    0       14
//!    1 __MERGED       58 T:.0001          _ctdt.o  data            0    0       10
//!                        LIB:c.o          c        bss            58    0       34
//!                        a.o              a.c      bss            8c    0        4
//! ```
//!
//! A row that starts a hunk has its number, name and size before the rest;
//! the other rows of the hunk have only the rest. `base` is the offset in the
//! hunk the row is in, and a module is told apart by its file and the
//! compilation unit (`punit`) the compiler named. With the default memory
//! model the BSS is in the data hunk after the data (`__MERGED` above), so a
//! module's data and BSS rows have the same hunk number.
//!
//! Checked against SAS/C 6.58 by running programs that print the addresses of
//! their own `static`s: a module's data and BSS offsets from the map plus a
//! variable's offset in the module are where the variable is.

/// What kind of section a map row is.
use crate::loader::{HunkFile, HunkKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Code,
    Data,
    Bss,
}

/// One row of the hunk section: a module's code, data or BSS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// The number of the hunk it is in.
    pub hunk: usize,
    pub file: String,
    /// The compilation unit the compiler named, empty if the row has none.
    pub unit: String,
    pub kind: Kind,
    /// In the hunk.
    pub base: u32,
    pub size: u32,
}

/// Where a module's data and BSS are: `(hunk number, offset in the hunk)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ModuleBases {
    pub data: Option<(usize, u32)>,
    pub bss: Option<(usize, u32)>,
}

#[derive(Debug, Clone, Default)]
pub struct LinkMap {
    entries: Vec<Entry>,
    /// The size each hunk's row gives, by hunk number.
    hunk_sizes: Vec<(usize, u32)>,
}

impl LinkMap {
    /// Reads the hunk section of `text`. `None` if it has none (not a map, or
    /// one written without the `H` option).
    pub fn parse(text: &str) -> Option<LinkMap> {
        let mut lines = text.lines();
        // The section starts at its title row's column heads.
        lines.find(|l| {
            let t: Vec<&str> = l.split_whitespace().collect();
            t.starts_with(&["num", "hunk", "size", "filename"])
        })?;
        let mut entries = Vec::new();
        let mut hunk_sizes = Vec::new();
        let mut hunk = None;
        for line in lines {
            // The next section's title row (`<name> <date> Symbol Section`).
            if line.contains(" Section ") || line.contains("Section  ") {
                break;
            }
            let tokens: Vec<&str> = line.split_whitespace().collect();
            if tokens.is_empty() {
                continue;
            }
            // From the right: type, base, alv, size.
            let n = tokens.len();
            if n < 5 {
                continue;
            }
            let (Some(kind), Some(base), Some(_alv), Some(size)) = (
                kind_of(tokens[n - 4]),
                hex(tokens[n - 3]),
                hex(tokens[n - 2]),
                hex(tokens[n - 1]),
            ) else {
                continue;
            };
            let mut rest = &tokens[..n - 4];
            // A row that starts a hunk: number, name and size, then the rest.
            // The hunks are numbered from 0 in order, which a module's file
            // name that happens to look like a number is not.
            if rest.len() >= 4
                && rest[0].bytes().all(|b| b.is_ascii_digit())
                && rest[0].parse() == Ok(hunk_sizes.len())
                && hex(rest[2]).is_some()
            {
                hunk = rest[0].parse().ok();
                if let (Some(number), Some(size)) = (hunk, hex(rest[2])) {
                    hunk_sizes.push((number, size));
                }
                rest = &rest[3..];
            }
            let Some(hunk) = hunk else { continue };
            let Some((file, unit)) = rest.split_first() else {
                continue;
            };
            entries.push(Entry {
                hunk,
                file: (*file).to_string(),
                unit: unit.join(" "),
                kind,
                base,
                size,
            });
        }
        (!entries.is_empty()).then_some(LinkMap {
            entries,
            hunk_sizes,
        })
    }

    /// Whether this is the map of `file`: every hunk in it is there, of the
    /// size the map gives (what is in the file, so a merged data hunk is
    /// counted without its BSS, as the map does). A map left from an earlier
    /// link of the program is not, and its offsets would put variables in the
    /// wrong places.
    pub fn fits(&self, file: &HunkFile) -> bool {
        !self.hunk_sizes.is_empty()
            && self.hunk_sizes.iter().all(|&(number, size)| {
                file.hunks.get(number).is_some_and(|h| {
                    let actual = if h.kind == HunkKind::Bss {
                        h.reserved_size
                    } else {
                        h.data.len()
                    };
                    actual == size as usize
                })
            })
    }

    /// Where the module whose code is at `code_base`, `code_size` bytes (as the
    /// `SRC6` block gives it, before the linker pads it), has its data and BSS. `None` if no module's code is there and of that size
    /// (a map of another link of the program), or more than one is (modules of
    /// several code hunks, or names cut off at the column's width to the same):
    /// then the map doesn't say which is meant.
    pub fn module_bases(&self, code_base: u32, code_size: u32) -> Option<ModuleBases> {
        // The linker pads a module's code to a longword.
        let padded = code_size.saturating_add(3) & !3;
        let mut code = self.entries.iter().filter(|e| {
            e.kind == Kind::Code && e.base == code_base && e.size == padded && e.size > 0
        });
        let module = code.next()?;
        if code.next().is_some() {
            return None;
        }
        let find = |kind| {
            let mut rows = self.entries.iter().filter(|e| {
                e.kind == kind && e.file == module.file && e.unit == module.unit && e.size > 0
            });
            let row = rows.next()?;
            // A module linked twice, or two with one name: not told apart.
            rows.next().is_none().then_some((row.hunk, row.base))
        };
        Some(ModuleBases {
            data: find(Kind::Data),
            bss: find(Kind::Bss),
        })
    }
}

fn kind_of(token: &str) -> Option<Kind> {
    match token {
        "code" => Some(Kind::Code),
        "data" => Some(Kind::Data),
        "bss" => Some(Kind::Bss),
        _ => None,
    }
}

fn hex(token: &str) -> Option<u32> {
    u32::from_str_radix(token, 16).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The hunk section of the map of two modules, `m1.c` with `int e1;
    /// static int z1; static int d1 = 3;` and `m2.c` with two statics, linked
    /// with SAS/C 6.58 (`slink ... MAP m.map H`), cut down to a few rows.
    const MAP: &str = "\
m                       02-Dec-26 16:09:22  Hunk Section                Page 1-1

 num hunk         size filename         punit    type         base  alv     size
   0 text         1a70 LIB:c.o          c        code            0    0      2a0
                       m1.o             m1.c     code          2a0    0       68
                       m2.o             m2.c     code          308    0       24
                       LIB:sc.lib       _constru code          32c    0       38
   1 __MERGED      2f8 m1.o             m1.c     data            0    0       30
                       m2.o             m2.c     data           30    0        4
                       LIB:c.o          c        bss           2f8    0       34
                       m1.o             m1.c     bss           32c    0        8
                       m2.o             m2.c     bss           334    0        4
                       LIB:sc.lib       base.c   bss           338    0        4
m                       02-Dec-26 16:09:22  Symbol Section               Page 2-1

symbol     offset:hunk symbol     offset:hunk symbol     offset:hunk
@exit         574:0    @main         598:0    @_XCEXIT      1e2:0
";

    #[test]
    fn a_modules_data_and_bss_are_found_from_where_its_code_is() {
        let map = LinkMap::parse(MAP).unwrap();
        assert_eq!(
            map.module_bases(0x2a0, 0x68),
            Some(ModuleBases {
                data: Some((1, 0)),
                bss: Some((1, 0x32c)),
            })
        );
        assert_eq!(
            map.module_bases(0x308, 0x24),
            Some(ModuleBases {
                data: Some((1, 0x30)),
                bss: Some((1, 0x334)),
            })
        );
        // The startup module has a BSS and no data.
        assert_eq!(
            map.module_bases(0, 0x2a0),
            Some(ModuleBases {
                data: None,
                bss: Some((1, 0x2f8)),
            })
        );
        // No module's code is at 0x2a1; the symbol section is not read.
        assert_eq!(map.module_bases(0x2a1, 0x68), None);
        assert_eq!(map.entries.len(), 10);
        // The module's code is there, but not of that size: another link.
        assert_eq!(map.module_bases(0x2a0, 0x70), None);
    }

    #[test]
    fn a_hunk_starts_with_its_number_and_the_rows_after_it_are_in_it() {
        let map = LinkMap::parse(MAP).unwrap();
        let hunks: Vec<usize> = map.entries.iter().map(|e| e.hunk).collect();
        assert_eq!(hunks, [0, 0, 0, 0, 1, 1, 1, 1, 1, 1]);
    }

    #[test]
    fn a_separate_bss_hunk_is_a_hunk_of_its_own() {
        let map = LinkMap::parse(
            "\
 num hunk         size filename         punit    type         base  alv     size
   0 text          100 a.o              a.c      code            0    0       40
   1 data           20 a.o              a.c      data            0    0       10
   2 bss            30 a.o              a.c      bss             0    0        4
",
        )
        .unwrap();
        assert_eq!(
            map.module_bases(0, 0x40),
            Some(ModuleBases {
                data: Some((1, 0)),
                bss: Some((2, 0)),
            })
        );
    }

    #[test]
    fn what_is_not_a_hunk_section_is_none() {
        assert!(LinkMap::parse("").is_none());
        assert!(LinkMap::parse("symbol offset:hunk\n@exit 574:0\n").is_none());
        // The heading, but no rows.
        assert!(LinkMap::parse(" num hunk         size filename\n").is_none());
    }

    #[test]
    fn two_modules_with_one_name_or_one_code_base_are_not_told_apart() {
        let map = LinkMap::parse(
            "\
 num hunk         size filename         punit    type         base  alv     size
   0 text          100 a.o              a.c      code            0    0       40
   1 data           20 a.o              a.c      data            0    0       10
                       a.o              a.c      data           10    0       10
                       b.o              b.c      code           40    0       10
   2 text           10 c.o              c.c      code           40    0       10
",
        )
        .unwrap();
        // `a.c`'s data is in the map twice: not placed, but the rest are.
        assert_eq!(
            map.module_bases(0, 0x40),
            Some(ModuleBases {
                data: None,
                bss: None
            })
        );
        // Two modules' code at 0x40, in two hunks.
        assert_eq!(map.module_bases(0x40, 0x10), None);
    }
}
