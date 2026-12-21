#!/bin/sh
# Runs cpuprobe on Amiberry (macOS app; change AMIBERRY for another install), booting a host
# directory whose Startup-Sequence runs it, and copies the result to ../results/amiberry-TAG.txt.
#
#   run_amiberry.sh TAG TEMPLATE CPU FPU       e.g.  a4000-040 A4000 68040 68040
#
# TEMPLATE is A500, A1200 or A4000: the config template Amiberry's own MCP/GUI would create, used
# here for the chipset, memory and everything else not set below. The templates set only the
# CPU model, FPU, 24-bit addressing, cpu_compatible and cpu_speed, so Amiberry's defaults apply
# to the MMU and the rest, and the JIT is switched off explicitly (cachesize=0, which disables it
# whatever its other flags say) so it cannot change what is measured. FPU is Amiberry's fpu_model (0 for none). ROM as for
# run_copperline.sh.
set -e
case "$1" in ""|*/*|*..*) echo "usage: $0 TAG ... (TAG a plain name)" >&2; exit 2;; esac
tag=$1 template=$2 cpu=$3 fpu=$4
here=$(cd "$(dirname "$0")/.." && pwd)
app=${AMIBERRY:-/Applications/Amiberry.app/Contents/MacOS/Amiberry}
confdir=${AMIBERRY_CONFIGS:-$HOME/Documents/Amiberry/Configurations}
rom=${ROM:-${COPPERLINE_ROM:-$HOME/src/external/Copperline/test-assets/Kickstart v3.1 r40.68 (1993)(Commodore)(A4000).rom}}
d=$(mktemp -d /tmp/cpuprobe-ab.XXXXXX)
mkdir -p "$d/S"
cp "$here/cpuprobe" "$d/"
printf 'cpuprobe PROBE:result.txt\n' > "$d/S/Startup-Sequence"
base=$confdir/tmpl-$template.uae
[ -f "$base" ] || { echo "create $base from Amiberry's $template template first" >&2; exit 2; }
cfg=cpuprobe-$tag.uae
grep -v -E '^(cpu_model|fpu_model|cachesize|kickstart_rom_file|filesystem2|uaehf)' "$base" > "$confdir/$cfg"
cat >> "$confdir/$cfg" <<CFG
cpu_model=$cpu
fpu_model=$fpu
cachesize=0
kickstart_rom_file=$rom
filesystem2=rw,DH0:PROBE:$d,6
CFG
"$app" --config "$cfg" -G > "$d/log.txt" 2>&1 &
pid=$!
i=0
while [ $i -lt 60 ]; do
  sleep 2; i=$((i + 1))
  if grep -q '^# done$' "$d/result.txt" 2>/dev/null; then sleep 1; break; fi
done
kill $pid 2>/dev/null || true; sleep 2; kill -9 $pid 2>/dev/null || true; wait $pid 2>/dev/null || true
rm -f "$confdir/$cfg"
if grep -q '^# done$' "$d/result.txt" 2>/dev/null; then
  cp "$d/result.txt" "$here/results/amiberry-$tag.txt"; echo "amiberry-$tag: ok"
else
  echo "amiberry-$tag: no complete result (see $d/log.txt; any partial output is $d/result.txt)"; exit 1
fi
rm -rf "$d"
