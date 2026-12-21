#!/bin/sh
# Runs cpuprobe on Copperline, booting a host directory whose Startup-Sequence runs it, and copies
# the result to ../results/copperline-TAG.txt.
#
#   run_copperline.sh TAG MODEL CPU FPU        e.g.  a4000-040 A4000 68040 true
#
# ROM names the Kickstart (default: $COPPERLINE_ROM, then Copperline's own test asset). It must
# suit the model: Kickstart 3.1 40.68 for A1200/A4000, 40.72 (A500/A600/A2000) for A500/A600.
# Copperline's Startup-Sequence boot needs no Workbench; the program is the only thing run.
set -e
case "$1" in ""|*/*|*..*) echo "usage: $0 TAG ... (TAG a plain name)" >&2; exit 2;; esac
tag=$1 model=$2 cpu=$3 fpu=$4
here=$(cd "$(dirname "$0")/.." && pwd)
rom=${ROM:-${COPPERLINE_ROM:-$HOME/src/external/Copperline/test-assets/Kickstart v3.1 r40.68 (1993)(Commodore)(A4000).rom}}
d=$(mktemp -d /tmp/cpuprobe-cl.XXXXXX)
mkdir -p "$d/S"
cp "$here/cpuprobe" "$d/"
printf 'cpuprobe PROBE:result.txt\n' > "$d/S/Startup-Sequence"
cat > "$d/cfg.toml" <<TOML
rom = "$rom"
[machine]
model = "$model"
[cpu]
model = "$cpu"
fpu = $fpu
[[filesys]]
path = "$d"
volume = "PROBE"
bootpri = 6
TOML
copperline --config "$d/cfg.toml" --noaudio > "$d/log.txt" 2>&1 &
pid=$!
i=0
while [ $i -lt 90 ]; do
  sleep 1; i=$((i + 1))
  if grep -q '^# done$' "$d/result.txt" 2>/dev/null; then sleep 1; break; fi
done
kill $pid 2>/dev/null || true; sleep 1; kill -9 $pid 2>/dev/null || true; wait $pid 2>/dev/null || true
if grep -q '^# done$' "$d/result.txt" 2>/dev/null; then
  cp "$d/result.txt" "$here/results/copperline-$tag.txt"; echo "copperline-$tag: ok"
else
  echo "copperline-$tag: no complete result (see $d/log.txt; any partial output is $d/result.txt)"; exit 1
fi
rm -rf "$d"
