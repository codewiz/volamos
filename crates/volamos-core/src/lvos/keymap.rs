//! Generated `keymap.library` LVO (library vector offset) metadata table.
//!
//! # Provenance
//!
//! Derived from AROS's `keymap.library` interface description
//! (`rom/keymap/keymap.conf`, the `##begin functionlist` block AROS's own build
//! generates the `.sfd`/`.fd` files from -- see `tools/gen_lvos.py` for
//! why this repo reads the `.conf` directly rather than a generated `.sfd`).
//!
//! - Source URL: <https://raw.githubusercontent.com/aros-development-team/AROS/d57636f86361b34ba7652dd1d9699b4349788844/rom/keymap/keymap.conf>
//! - Source commit: d57636f86361b34ba7652dd1d9699b4349788844
//! - Generated: 2026-11-28
//! - Generator: `tools/gen_lvos.py`
//!
//! Only uncopyrightable interface facts were extracted from the source --
//! function names, LVO offsets, and argument-register assignments -- as
//! bare data; no descriptive text, comments, or file structure from the
//! source was copied. This file is licensed under the same terms as the
//! rest of this repository: MIT OR Apache-2.0.
//!
//! DO NOT EDIT BY HAND. Regenerate with `tools/gen_lvos.py`.

use crate::cpu::{AddressRegister, DataRegister};
use crate::lvos::{ArgReg, LvoEntry};

/// The full `keymap.library` LVO table (all known functions, not just the
/// ones this runtime currently implements handlers for -- this way
/// unknown-call diagnostics can print a real function name for any of
/// them, not just the handful we emulate).
pub static KEYMAP_LVOS: &[LvoEntry] = &[
    LvoEntry {
        name: "SetKeyMapDefault",
        lvo: -30,
        args: &[ArgReg::A(AddressRegister(0))],
        private: false,
    },
    LvoEntry {
        name: "AskKeyMapDefault",
        lvo: -36,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "MapRawKey",
        lvo: -42,
        args: &[
            ArgReg::A(AddressRegister(0)),
            ArgReg::A(AddressRegister(1)),
            ArgReg::D(DataRegister(1)),
            ArgReg::A(AddressRegister(2)),
        ],
        private: false,
    },
    LvoEntry {
        name: "MapANSI",
        lvo: -48,
        args: &[
            ArgReg::A(AddressRegister(0)),
            ArgReg::D(DataRegister(0)),
            ArgReg::A(AddressRegister(1)),
            ArgReg::D(DataRegister(1)),
            ArgReg::A(AddressRegister(2)),
        ],
        private: false,
    },
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lvos::find_by_name;

    // Sanity-check a handful of well-known LVOs against published AmigaOS
    // keymap.library values (see docs/plan.md's T7/T12 entries).
    #[test]
    fn known_lvos_match_amigaos() {
        let cases: &[(&str, i32)] = &[
            ("MapRawKey", -42),
            ("MapANSI", -48),
            ("AskKeyMapDefault", -36),
            ("SetKeyMapDefault", -30),
        ];
        for (name, lvo) in cases {
            let entry = find_by_name(KEYMAP_LVOS, name)
                .unwrap_or_else(|| panic!("missing LVO entry for {name}"));
            assert_eq!(entry.lvo, *lvo, "{name} LVO mismatch");
        }
    }
}
