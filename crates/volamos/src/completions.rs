//! `--completions SHELL` (issue #457): clap_complete's script for [`Cli`],
//! adjusted so a shell stops offering volamos's own flags once
//! `<program>` has been typed.
//!
//! Everything after `<program>` is the guest's argv, however flag-like it
//! looks (see [`split_program_boundary`]), but clap_complete's static
//! scripts don't know that: `trailing_var_arg` changes how clap *parses*,
//! not what the generated scripts offer, so `volamos prog -<TAB>` would
//! list volamos's sixty-odd flags as if they applied. Each shell needs its
//! own fix, applied to clap_complete's output rather than written from
//! scratch so the flag lists themselves never drift from [`Cli`]:
//!
//! - **bash**: a wrapper around clap's `_volamos` that finds `<program>`
//!   the way [`split_program_boundary`] does (value-taking flags, short
//!   clusters such as `-vV`, and `--`) and, past it, returns no
//!   candidates, so `complete -o default` falls back to file names.
//! - **zsh**: `_arguments -A '-*'`, zsh's own "no options after the first
//!   non-option argument". `_arguments` already knows which options take
//!   a value, so `-V SYS:/x` isn't mistaken for `<program>`.
//! - **fish**: every `complete` line gets a condition that is false past
//!   `<program>`, and one more line offers file names there.
//! - **elvish, PowerShell**: unchanged, so they still offer flags after
//!   `<program>`. The user docs say so.
//!
//! Each edit checks the text it anchors on. If a clap_complete upgrade
//! changes that text, [`script`] prints clap's script unadjusted rather
//! than failing, and this module's tests catch the change.
//!
//! [`Cli`]: crate::Cli
//! [`split_program_boundary`]: crate::split_program_boundary

use clap::CommandFactory;
use clap_complete::Shell;

use crate::{Cli, value_flag_spellings, value_short_letters};

/// The completion script for `shell`, as `--completions` prints it.
pub(crate) fn script(shell: Shell) -> String {
    let mut out = Vec::new();
    clap_complete::generate(shell, &mut Cli::command(), "volamos", &mut out);
    let generated = String::from_utf8(out).expect("clap_complete writes UTF-8");
    let adjusted = match shell {
        Shell::Bash => bash(&generated),
        Shell::Zsh => zsh(&generated),
        Shell::Fish => fish(&generated),
        _ => None,
    };
    // An edit that no longer applies still leaves a working script, just
    // one that offers flags after <program> too.
    adjusted.unwrap_or(generated)
}

/// `text` with `from` replaced by `to`, if `from` occurs exactly once.
fn replace_once(text: &str, from: &str, to: &str) -> Option<String> {
    (text.matches(from).count() == 1).then(|| text.replacen(from, to, 1))
}

/// The value-taking flags, space-separated: the ones whose next word is a
/// value rather than `<program>`.
fn value_flags_words() -> String {
    value_flag_spellings().join(" ")
}

/// A regex for a short-flag cluster whose *first* value-taking letter is
/// its last character, so the next word is that flag's value (`-vV`, not
/// `-VWORK:/data`): `short_cluster_takes_next_token`'s rule.
fn cluster_takes_next_regex() -> String {
    let letters: String = value_short_letters().iter().collect();
    format!("^-[^-{letters}][^{letters}]*[{letters}]$")
}

fn bash(generated: &str) -> Option<String> {
    let registration_start = generated.find("if [[ \"${BASH_VERSINFO[0]}\" -eq 4")?;
    let (functions, registration) = generated.split_at(registration_start);
    let registration = registration.replace("complete -F _volamos ", "complete -F _volamos_args ");
    if registration.matches("complete -F _volamos_args ").count() != 2 {
        return None;
    }
    Some(format!(
        r#"{functions}# volamos: past <program> (or a `--`, which makes the next word
# <program>), every word is the guest's, so offer no flags there;
# `complete -o default` then completes file names. The words come from
# COMP_LINE, not COMP_WORDS, which bash splits at every `:` (SYS:/x).
_volamos_args() {{
    local line="${{COMP_LINE:0:COMP_POINT}}" word skip=0
    local -a words
    read -ra words <<< "$line"
    # The word being completed isn't finished, so it can't be <program>.
    [[ "$line" =~ [[:space:]]$ ]] || unset 'words[${{#words[@]}}-1]'
    for word in "${{words[@]:1}}"; do
        if [[ $skip -eq 1 ]]; then
            skip=0
            continue
        fi
        case "$word" in
            --)
                COMPREPLY=()
                return 0
                ;;
            {value_flags})
                skip=1
                ;;
            -?*)
                [[ "$word" =~ {cluster} ]] && skip=1
                ;;
            *)
                COMPREPLY=()
                return 0
                ;;
        esac
    done
    _volamos "$@"
}}

{registration}"#,
        value_flags = value_flags_words().replace(' ', "|"),
        cluster = cluster_takes_next_regex(),
    ))
}

fn zsh(generated: &str) -> Option<String> {
    // clap_complete escapes `:` in a flag's description but not in its
    // value name, and `_arguments` splits a spec at every unescaped `:`.
    // `-V`'s `NAME:hostdir` then reads as message `NAME` and action
    // `hostdir:_default`, and zsh misplaces `-V`'s argument; with `-A`
    // below, that ends option completion before <program>. With the
    // description's own colons escaped, `]:` only ever starts a value
    // name, so the replacement can't touch anything else. Reported as
    // https://github.com/clap-rs/clap/issues/6586; once clap_complete
    // escapes value names itself this finds nothing to replace, and can
    // go.
    let mut escaped = generated.to_string();
    for arg in Cli::command().get_arguments() {
        for name in arg.get_value_names().into_iter().flatten() {
            if name.contains(':') {
                escaped = escaped.replace(
                    &format!("]:{name}:"),
                    &format!("]:{}:", name.replace(':', "\\:")),
                );
            }
        }
    }
    let with_stack = replace_once(
        &escaped,
        "_arguments_options=(-s -S -C)",
        "_arguments_options=(-s -S -C -A '-*')",
    )?;
    replace_once(
        &with_stack,
        "_arguments_options=(-s -C)",
        "_arguments_options=(-s -C -A '-*')",
    )
}

fn fish(generated: &str) -> Option<String> {
    let guarded = generated.replace(
        "complete -c volamos ",
        "complete -c volamos -n 'not __volamos_past_program' ",
    );
    if !guarded.contains("-n 'not __volamos_past_program'") {
        return None;
    }
    Some(format!(
        r#"# volamos: past <program> (or a `--`, which makes the next word
# <program>), every word is the guest's, so its flags are offered only
# before it, and file names after it. `commandline -x` is fish 4's name
# for fish 3's `-o`.
function __volamos_past_program
    set -l words (commandline -xpc 2>/dev/null; or commandline -opc)
    set -e words[1]
    set -l value_flags {value_flags}
    set -l skip 0
    for word in $words
        if test $skip -eq 1
            set skip 0
        else if test "$word" = --
            return 0
        else if contains -- $word $value_flags
            set skip 1
        else if string match -qr -- '{cluster}' $word
            set skip 1
        else if string match -qr -- '^-.' $word
        else
            return 0
        end
    end
    return 1
end

{guarded}complete -c volamos -n __volamos_past_program -F
"#,
        value_flags = value_flags_words(),
        cluster = cluster_takes_next_regex(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_shell_generates() {
        for shell in [
            Shell::Bash,
            Shell::Elvish,
            Shell::Fish,
            Shell::PowerShell,
            Shell::Zsh,
        ] {
            assert!(script(shell).contains("no-config"), "{shell}");
        }
    }

    #[test]
    fn bash_registers_the_program_aware_wrapper() {
        let s = script(Shell::Bash);
        assert!(s.contains("_volamos_args() {"));
        assert!(!s.contains("complete -F _volamos "));
        assert!(s.contains("--volume|"), "value flags become a case pattern");
    }

    #[test]
    fn zsh_stops_options_at_the_first_argument() {
        assert_eq!(script(Shell::Zsh).matches("-A '-*'").count(), 2);
    }

    #[test]
    fn zsh_value_names_have_their_colons_escaped() {
        let s = script(Shell::Zsh);
        assert!(s.contains(r"]:NAME\:hostdir:_default"));
        assert!(s.contains(r"]:[ADDR\:]PORT:_default"));
        assert!(!s.contains("]:NAME:hostdir:"));
    }

    #[test]
    fn fish_guards_every_flag() {
        let s = script(Shell::Fish);
        let unguarded = s
            .lines()
            .filter(|l| {
                l.starts_with("complete -c volamos ") && !l.contains("__volamos_past_program")
            })
            .count();
        assert_eq!(unguarded, 0);
    }
}
