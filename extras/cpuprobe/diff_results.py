#!/usr/bin/env python3
"""Compares two cpuprobe result files, test by test.

    diff_results.py hardware.txt volamos.txt

Prints the header lines that differ (the CPU, Kickstart and so on, which a comparison between a
real machine and volamos expects to differ little) and then each test whose line differs. Exit
status is 1 if any test differs, so it can gate a script.
"""
import sys


def read(path):
    header, tests = {}, {}
    with open(path, encoding="latin-1") as f:
        for line in f:
            line = line.rstrip("\n")
            if not line or line.startswith("#"):
                continue
            name, tab, result = line.partition("\t")
            if tab:
                tests[name] = result
            else:
                key, _, value = line.partition(" ")
                header[key] = value
    return header, tests


def main():
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    ha, ta = read(sys.argv[1])
    hb, tb = read(sys.argv[2])
    for key in sorted(set(ha) | set(hb)):
        if ha.get(key) != hb.get(key):
            print(f"header {key}: {ha.get(key)!r} != {hb.get(key)!r}")
    differ = 0
    for name in list(ta) + [n for n in tb if n not in ta]:
        a, b = ta.get(name), tb.get(name)
        if a != b:
            differ += 1
            print(f"{name}\n  {sys.argv[1]}: {a}\n  {sys.argv[2]}: {b}")
    print(f"{differ} of {len(set(ta) | set(tb))} tests differ")
    sys.exit(1 if differ else 0)


main()
