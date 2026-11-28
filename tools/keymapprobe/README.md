# keymapprobe

A small C program that records what `keymap.library` does (issue #462), with
the ROM's default keymap in force:

- the default keymap's own tables, as `AskKeyMapDefault()` returns them;
- `MapRawKey` of every raw code under 25 qualifier sets, after each of the
  five dead keys under nine, and with the dead key's own qualifier varied;
- `ie_Prev2DownCode`, key-up, high-byte, non-key, `ie_SubClass` and chained
  events, `length` limits (including negative ones), and an explicit
  `keyMap`;
- `MapANSI` of every byte and of some strings, counts and buffer sizes;
- `console.device`'s `RawKeyConvert` against `MapRawKey` for every
  non-chain event above, summarised as one `rkc-same`/`rkc-differ` line.

Run the same binary on a real Kickstart and under volamos and compare.

```sh
./build.sh                  # needs m68k-amigaos-gcc
volamos tools/keymapprobe/keymapprobe > volamos.txt
```

An optional first argument names a file to write to instead of standard
output, which is what to use on a real machine: there, standard output is a
console window. With Copperline, before any `SetMap`:

```toml
[[filesys]]
path = "/path/to/empty/env"
volume = "ENV"
```

```sh
copperline --model A600 --config kmp.toml --noaudio \
    --run tools/keymapprobe/keymapprobe --run-args "RunProg:RESULT.TXT" \
    --exit-on-return KICK31.rom
```

Apart from the addresses in the table dump, and the ROM's entries for raw
codes `$78`-`$7F` (which never give bytes, so volamos leaves them `KCF_NOP`),
volamos's output matches real Kickstart 3.1 line for line.

`crates/volamos-core/tests/data/keymap-ks31.txt` is this program's output on
Kickstart 3.1 (40.63, A600, 68000; `keymap.library` 40.4), without the table
dump. Unit tests in `crates/volamos-core/src/keymap.rs` check every row.
